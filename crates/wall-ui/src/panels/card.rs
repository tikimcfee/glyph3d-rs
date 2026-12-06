//! A card: a framed, padded block with a title row (a status stripe, a title and
//! an optional right-aligned subtitle), key/value rows (the key in the UI's sans
//! face and dim, the value monospace), optional bars, notes, and footer actions.
//!
//! Builder style and stateless: build a [`Card`] each frame, call [`Card::show`],
//! read which action was clicked from the [`CardResponse`]. [`grid`] lays cards
//! out in a wrapping grid that fills a width (one column when narrow).
//!
//! Colours come from the docked panels' theme (`super::docked`).

use super::docked::{BAR_TRACK_BG, BORDER, BRIGHT, DESC_TEXT, LABEL, MUTED, NOTICE_BG, TEXT};
use super::text::WrapText;
use super::theme::BTN_ON_BG;

/// Title text size (sans).
const TITLE_PX: f32 = 13.0;
/// Key and note text size (sans).
const KEY_PX: f32 = 11.5;
/// Value text size (monospace).
const VALUE_PX: f32 = 11.0;
/// A row's detail line (sans, dim).
const DETAIL_PX: f32 = 10.5;
/// Inner padding, px.
const PAD: i8 = 10;
/// The status stripe down the card's left edge, px.
const STRIPE_W: f32 = 3.0;
/// A bar's height, px.
const BAR_H: f32 = 5.0;

/// One row of a card: a key and its value, with an optional detail line and bar.
#[derive(Clone, Debug, PartialEq)]
pub struct CardRow {
    key: String,
    value: String,
    value_color: egui::Color32,
    detail: String,
    bar: Option<(f32, egui::Color32)>,
}

impl CardRow {
    /// A row naming `key`, with no value yet.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: String::new(),
            value_color: BRIGHT,
            detail: String::new(),
            bar: None,
        }
    }

    /// The value, right-aligned and monospace.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = value.into();
        self
    }

    /// The value's colour (default: the theme's bright text).
    pub fn value_color(mut self, color: egui::Color32) -> Self {
        self.value_color = color;
        self
    }

    /// A dim line under the key (a reset time, a source).
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// A bar under the row: `fraction` (clamped to 0..=1) filled in `color`.
    pub fn bar(mut self, fraction: f32, color: egui::Color32) -> Self {
        self.bar = Some((fraction, color));
        self
    }
}

#[derive(Clone, Debug)]
enum Part {
    Row(CardRow),
    Note(String, egui::Color32),
    Text(WrapText),
    Fold(Fold),
}

/// A section of a card that opens and closes: collapsed, its label and a one-line summary
/// ("3 notes"); open, its body under the label. The card holds no state: the caller says
/// whether it is open and hears which fold was toggled ([`CardResponse::toggled`]).
#[derive(Clone, Debug)]
struct Fold {
    key: String,
    label: String,
    summary: String,
    body: Vec<WrapText>,
    open: bool,
}

/// A card, built each frame and drawn by [`Card::show`].
#[derive(Clone, Debug)]
pub struct Card {
    header: Option<WrapText>,
    title: String,
    title_color: egui::Color32,
    subtitle: String,
    status: Option<egui::Color32>,
    selectable: Option<bool>,
    parts: Vec<Part>,
    actions: Vec<Action>,
}

/// A footer button: its label, whether it is on, and what its hover says (why it is off).
#[derive(Clone, Debug)]
struct Action {
    label: String,
    enabled: bool,
    tip: String,
}

/// What a shown card reports.
pub struct CardResponse {
    /// The card's whole rect.
    pub response: egui::Response,
    /// The index (in the order added) of the footer action clicked this frame.
    pub clicked: Option<usize>,
    /// The key of the fold whose label was clicked this frame (to open or close it).
    pub toggled: Option<String>,
    /// Whether the header or title of a selectable card was clicked.
    pub title_clicked: bool,
}

impl Card {
    /// A card titled `title`.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            header: None,
            title: title.into(),
            title_color: LABEL,
            subtitle: String::new(),
            status: None,
            selectable: None,
            parts: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// A line above the title: what the record is at a glance (its number, state, owner,
    /// priority), as pills and ids that wrap.
    pub(crate) fn header(mut self, header: WrapText) -> Self {
        self.header = Some(header);
        self
    }

    /// Makes the header and title a click target ([`CardResponse::title_clicked`]); a
    /// `selected` card is outlined.
    pub(crate) fn selectable(mut self, selected: bool) -> Self {
        self.selectable = Some(selected);
        self
    }

    /// A paragraph across the card.
    pub(crate) fn text(mut self, text: WrapText) -> Self {
        self.parts.push(Part::Text(text));
        self
    }

    /// A section that opens and closes (see [`Fold`]): `key` names it in
    /// [`CardResponse::toggled`]; collapsed it reads "▸ `label` · `summary`".
    pub(crate) fn fold(
        mut self,
        key: impl Into<String>,
        label: impl Into<String>,
        summary: impl Into<String>,
        body: Vec<WrapText>,
        open: bool,
    ) -> Self {
        self.parts.push(Part::Fold(Fold {
            key: key.into(),
            label: label.into(),
            summary: summary.into(),
            body,
            open,
        }));
        self
    }

    /// The title's colour (default: the theme's label colour).
    pub fn title_color(mut self, color: egui::Color32) -> Self {
        self.title_color = color;
        self
    }

    /// Dim text at the title row's right end.
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = subtitle.into();
        self
    }

    /// A status colour, drawn as a stripe down the card's left edge.
    pub fn status(mut self, color: egui::Color32) -> Self {
        self.status = Some(color);
        self
    }

    /// A key/value row (see [`CardRow`]).
    pub fn row(mut self, row: CardRow) -> Self {
        self.parts.push(Part::Row(row));
        self
    }

    /// A plain key and monospace value.
    pub fn kv(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.row(CardRow::new(key).value(value))
    }

    /// A line of prose across the card.
    pub fn note(mut self, text: impl Into<String>, color: egui::Color32) -> Self {
        self.parts.push(Part::Note(text.into(), color));
        self
    }

    /// A footer button; [`CardResponse::clicked`] names it by the order added.
    pub fn action(self, label: impl Into<String>) -> Self {
        self.action_tip(label, true, "")
    }

    /// A footer button that can be off (drawn dim, never clicked).
    pub fn action_enabled(self, label: impl Into<String>, enabled: bool) -> Self {
        self.action_tip(label, enabled, "")
    }

    /// A footer button that can be off, and says on hover what `tip` says (why it is off).
    pub fn action_tip(
        mut self,
        label: impl Into<String>,
        enabled: bool,
        tip: impl Into<String>,
    ) -> Self {
        self.actions.push(Action {
            label: label.into(),
            enabled,
            tip: tip.into(),
        });
        self
    }

    /// The status stripe's colour, if any.
    pub fn status_color(&self) -> Option<egui::Color32> {
        self.status
    }

    /// Whether the card has anything under its title.
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty() && self.actions.is_empty()
    }

    /// Draw the card `width` px wide (its frame included).
    pub fn show(self, ui: &mut egui::Ui, width: f32) -> CardResponse {
        let mut clicked = None;
        let mut toggled = None;
        let mut title_clicked = false;
        let inner_w = (width - 2.0 * f32::from(PAD) - 2.0).max(40.0);
        let border = if self.selectable == Some(true) {
            SELECTED_BORDER
        } else {
            BORDER
        };
        let frame = egui::Frame::NONE
            .fill(NOTICE_BG)
            .stroke(egui::Stroke::new(1.0, border))
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::same(PAD));
        let resp = frame.show(ui, |ui| {
            // A grid row is horizontal; the card's own contents stack.
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 4.0;
                let top = ui.scope(|ui| {
                    if let Some(header) = &self.header {
                        header.clone().show(ui, inner_w);
                    }
                    if !self.title.is_empty() || !self.subtitle.is_empty() {
                        title_row(ui, &self.title, self.title_color, &self.subtitle);
                    }
                });
                if self.selectable.is_some() {
                    let resp = ui
                        .interact(
                            top.response.rect,
                            ui.id().with("card_title"),
                            egui::Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    title_clicked = resp.clicked();
                }
                if !self.parts.is_empty() {
                    ui.add_space(2.0);
                }
                for part in &self.parts {
                    match part {
                        Part::Row(row) => show_row(ui, row, inner_w),
                        Part::Text(text) => {
                            text.clone().show(ui, inner_w);
                        }
                        Part::Fold(fold) => {
                            if show_fold(ui, fold, inner_w) {
                                toggled = Some(fold.key.clone());
                            }
                        }
                        Part::Note(text, color) => {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(text)
                                        .font(egui::FontId::proportional(KEY_PX))
                                        .color(*color),
                                )
                                .wrap(),
                            );
                        }
                    }
                }
                if !self.actions.is_empty() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for (i, action) in self.actions.iter().enumerate() {
                            let b = egui::Button::new(
                                egui::RichText::new(&action.label)
                                    .font(egui::FontId::proportional(KEY_PX))
                                    .color(if action.enabled { TEXT } else { MUTED }),
                            )
                            .fill(BTN_ON_BG)
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .corner_radius(egui::CornerRadius::same(4));
                            let mut resp = ui
                                .add_enabled(action.enabled, b)
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            // Why it is off, shown only while it is.
                            if !action.enabled && !action.tip.is_empty() {
                                resp = resp.on_disabled_hover_text(&action.tip);
                            }
                            if resp.clicked() {
                                clicked = Some(i);
                            }
                        }
                    });
                }
            });
        });
        if let Some(color) = self.status {
            let r = resp.response.rect;
            let stripe = egui::Rect::from_min_max(
                egui::pos2(r.min.x + 1.0, r.min.y + 6.0),
                egui::pos2(r.min.x + 1.0 + STRIPE_W, r.max.y - 6.0),
            );
            ui.painter()
                .rect_filled(stripe, egui::CornerRadius::same(1), color);
        }
        CardResponse {
            response: resp.response,
            clicked,
            toggled,
            title_clicked,
        }
    }

    /// The height the card takes at `width`, laid out where nothing is drawn (to size a
    /// list's rows before they are in view).
    pub(crate) fn height(&self, ui: &egui::Ui, width: f32) -> f32 {
        // A Ui of its own, not a child: a child would take an id from the parent's sequence
        // and shift the ids of every widget after the list.
        let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, f32::INFINITY));
        let mut measure = egui::Ui::new(
            ui.ctx().clone(),
            ui.id().with("card_measure"),
            egui::UiBuilder::new()
                .layer_id(ui.layer_id())
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min))
                .style(ui.style().clone())
                .invisible(),
        );
        self.clone()
            .show(&mut measure, width)
            .response
            .rect
            .height()
    }
}

/// A selected card's outline.
const SELECTED_BORDER: egui::Color32 = egui::Color32::from_rgb(0x5f, 0x8f, 0xd8);

/// A fold's label line, then its body when open; whether the label was clicked.
fn show_fold(ui: &mut egui::Ui, fold: &Fold, inner_w: f32) -> bool {
    let arrow = if fold.open { "▾" } else { "▸" };
    let mut label = WrapText::new().sans(format!("{arrow} {}", fold.label), KEY_PX, DESC_TEXT);
    if !fold.open && !fold.summary.is_empty() {
        label = label.sans(format!(" · {}", fold.summary), DETAIL_PX, MUTED);
    }
    let resp = label.show(ui, inner_w);
    let hit = ui
        .interact(resp.rect, resp.id.with("fold"), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if fold.open {
        for paragraph in &fold.body {
            ui.horizontal(|ui| {
                ui.add_space(FOLD_INDENT);
                paragraph.clone().show(ui, inner_w - FOLD_INDENT);
            });
        }
    }
    hit.clicked()
}

/// How far a fold's body is set in under its label.
const FOLD_INDENT: f32 = 12.0;

fn title_row(ui: &mut egui::Ui, title: &str, color: egui::Color32, subtitle: &str) {
    let title = WrapText::new().sans(title, TITLE_PX, color);
    let subtitle = (!subtitle.is_empty()).then(|| WrapText::new().sans(subtitle, DETAIL_PX, MUTED));
    pair_row(ui, title, subtitle);
}

/// The least room between a row's left and right sides when they share a line.
const PAIR_GAP: f32 = 12.0;

/// How far a right side that goes under its left side is set in.
const UNDER_INDENT: f32 = 10.0;

/// A line with `left` at its start and `right` at its end when both fit on it whole;
/// otherwise `left` wraps across the row and `right` wraps on the lines under it, set in.
/// Nothing is cut: a long value goes under its key rather than eliding.
fn pair_row(ui: &mut egui::Ui, left: WrapText, right: Option<WrapText>) {
    let width = ui.available_width();
    let Some(right) = right else {
        left.show(ui, width);
        return;
    };
    let left_w = left.galley(ui, f32::INFINITY).size().x;
    let right_w = right.galley(ui, f32::INFINITY).size().x;
    if left_w + PAIR_GAP + right_w <= width {
        ui.horizontal(|ui| {
            left.show(ui, left_w);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                right.show(ui, right_w);
            });
        });
    } else {
        left.show(ui, width);
        ui.horizontal(|ui| {
            ui.add_space(UNDER_INDENT);
            right.show(ui, width - UNDER_INDENT);
        });
    }
}

fn show_row(ui: &mut egui::Ui, row: &CardRow, inner_w: f32) {
    let key = WrapText::new().sans(&row.key, KEY_PX, DESC_TEXT);
    let value = (!row.value.is_empty())
        .then(|| WrapText::new().mono(&row.value, VALUE_PX, row.value_color));
    pair_row(ui, key, value);
    if let Some((fraction, color)) = row.bar {
        draw_bar(ui, inner_w, fraction, color);
    }
    if !row.detail.is_empty() {
        WrapText::new()
            .sans(&row.detail, DETAIL_PX, MUTED)
            .show(ui, ui.available_width());
    }
}

/// Paint a `5 px` horizontal progress bar (`width * fraction.clamp(0.0, 1.0)` exact fill,
/// no minimum floor) over [`BAR_TRACK_BG`].
pub(crate) fn draw_bar(ui: &mut egui::Ui, width: f32, fraction: f32, color: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, BAR_H), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let round = egui::CornerRadius::same(2);
    ui.painter().rect_filled(rect, round, BAR_TRACK_BG);
    let f = fraction.clamp(0.0, 1.0);
    if f > 0.0 {
        let fill = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * f, BAR_H));
        ui.painter().rect_filled(fill, round, color);
    }
}

/// Space between cards, px.
pub const GRID_GAP: f32 = 8.0;

/// How many columns of cards at least `min_card_w` wide fit in `width`, and
/// each card's width (the columns fill `width` exactly; at least one column).
pub fn grid_columns(width: f32, min_card_w: f32) -> (usize, f32) {
    let cols = (((width + GRID_GAP) / (min_card_w + GRID_GAP)).floor() as usize).max(1);
    let card_w = ((width - GRID_GAP * (cols - 1) as f32) / cols as f32).max(1.0);
    (cols, card_w)
}

/// Lay `cards` out in a wrapping grid `width` px wide, each card at least
/// `min_card_w` (one column when narrower). Returns each card's response, in
/// order.
pub fn grid(ui: &mut egui::Ui, width: f32, min_card_w: f32, cards: Vec<Card>) -> Vec<CardResponse> {
    let (cols, card_w) = grid_columns(width, min_card_w);
    let mut out = Vec::with_capacity(cards.len());
    let mut cards = cards.into_iter().peekable();
    while cards.peek().is_some() {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = GRID_GAP;
            for card in cards.by_ref().take(cols) {
                out.push(card.show(ui, card_w));
            }
        });
        ui.add_space(GRID_GAP - ui.spacing().item_spacing.y);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        f: &mut dyn FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let mut out = ctx.run_ui(raw, |ui| f(ui));
        // Nothing applies the font atlas here; epaint asserts (debug) that
        // a delta is applied or cleared before it is dropped.
        out.textures_delta.clear();
        out
    }

    fn sample() -> Card {
        Card::new("claude · max")
            .subtitle("hub")
            .status(super::super::docked::OK_GREEN)
            .row(
                CardRow::new("session")
                    .value("37%")
                    .bar(0.37, super::super::docked::OK_GREEN)
                    .detail("resets 2:13pm · in 2h 13m"),
            )
            .kv("tokens", "1,204,330")
            .note("figures from llm-exp", MUTED)
            .action("Refresh")
            .action("Open")
    }

    #[test]
    fn a_card_draws_its_title_rows_and_actions_and_reports_the_click() {
        let ctx = egui::Context::default();
        let mut rects = Vec::new();
        let out = run(&ctx, Vec::new(), &mut |ui| {
            let r = sample().show(ui, 300.0);
            assert_eq!(r.clicked, None);
            rects.push(r.response.rect);
        });
        assert!(!out.shapes.is_empty());
        let card = rects[0];
        assert!((card.width() - 300.0).abs() < 1.0, "card is {card:?}");

        // Find the "Open" button by its text, then click it.
        let texts: Vec<(String, egui::Rect)> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => {
                    Some((t.galley.text().to_owned(), t.visual_bounding_rect()))
                }
                _ => None,
            })
            .collect();
        for want in [
            "claude · max",
            "hub",
            "session",
            "37%",
            "tokens",
            "Refresh",
            "Open",
        ] {
            assert!(
                texts.iter().any(|(t, _)| t == want),
                "no {want:?} in {texts:?}"
            );
        }
        let open = texts.iter().find(|(t, _)| t == "Open").unwrap().1.center();
        let mut clicked = Vec::new();
        for pressed in [true, false] {
            let events = vec![
                egui::Event::PointerMoved(open),
                egui::Event::PointerButton {
                    pos: open,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            run(&ctx, events, &mut |ui| {
                clicked.push(sample().show(ui, 300.0).clicked);
            });
        }
        assert_eq!(clicked, [None, Some(1)]);
    }

    /// Each text drawn in `out`: its whole text, its ink, whether it was cut.
    fn texts(out: &egui::FullOutput) -> Vec<(String, egui::Rect, bool)> {
        out.shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some((
                    t.galley.text().to_owned(),
                    t.visual_bounding_rect(),
                    t.galley.elided,
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_long_value_wraps_under_its_key_and_nothing_is_cut() {
        let ctx = egui::Context::default();
        let long_value = "resets at 2:13pm on the 5th, in 2 hours and 13 minutes, then weekly";
        let long_key = "extra usage credits bought this month for the shared team plan";
        let out = run(&ctx, Vec::new(), &mut |ui| {
            Card::new("t")
                .kv("tokens", "1,204,330")
                .kv("window", long_value)
                .kv(long_key, "37%")
                .show(ui, 300.0);
        });
        let shown = texts(&out);
        // Every text is drawn whole: nothing elided, nothing past the card.
        for t in ["tokens", "1,204,330", "window", long_value, long_key, "37%"] {
            let found = shown.iter().find(|(s, _, _)| s == t);
            let Some((_, rect, cut)) = found else {
                panic!("{t:?} not drawn whole: {shown:?}");
            };
            assert!(!cut, "{t:?} elided: {shown:?}");
            assert!(
                rect.max.x <= 300.0 + 0.5,
                "{t:?} runs past the card: {rect:?}"
            );
        }
        let rect = |t: &str| {
            shown
                .iter()
                .find(|(s, _, _)| s == t)
                .map(|(_, r, _)| *r)
                .unwrap()
        };
        // A pair that fits stays on one line; a value too long for the room beside its key
        // goes under the key, wrapped.
        assert!((rect("tokens").center().y - rect("1,204,330").center().y).abs() < 3.0);
        assert!(
            rect(long_value).min.y >= rect("window").max.y - 1.0,
            "{shown:?}"
        );
        assert!(
            rect(long_value).height() > rect("window").height() * 1.5,
            "it wraps"
        );
        assert!(rect("37%").min.y >= rect(long_key).max.y - 1.0, "{shown:?}");
    }

    /// A list card: a header line, a title, a paragraph and two folds, the first open.
    fn record(open: bool) -> Card {
        Card::new("Make fleet rows readable")
            .header(WrapText::new().mono("#14 open +3", 10.0, TEXT))
            .selectable(false)
            .text(WrapText::new().sans("blocked: waiting on review", 11.0, TEXT))
            .fold(
                "body",
                "description",
                "",
                vec![WrapText::new().sans("BODY_PARAGRAPH wrapped under its label", 11.0, TEXT)],
                open,
            )
            .fold(
                "notes",
                "notes",
                "2 notes",
                vec![WrapText::new().sans("NOTE_ONE", 11.0, TEXT)],
                false,
            )
    }

    #[test]
    fn a_fold_shows_its_summary_closed_and_its_body_open_and_reports_a_toggle() {
        let ctx = egui::Context::default();
        let names = |out: &egui::FullOutput| -> Vec<String> {
            texts(out).into_iter().map(|(s, _, _)| s).collect()
        };
        // Closed (the default): labels and summaries, no bodies.
        let out = run(&ctx, Vec::new(), &mut |ui| {
            record(false).show(ui, 300.0);
        });
        let shown = names(&out);
        assert!(
            shown.iter().any(|t| t.contains("▸ description")),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|t| t.contains("▸ notes") && t.contains("2 notes")),
            "{shown:?}"
        );
        assert!(
            !shown.iter().any(|t| t.contains("BODY_PARAGRAPH")),
            "{shown:?}"
        );
        assert!(shown.iter().any(|t| t.contains("#14 open +3")), "{shown:?}");
        // Open: the body under its label; the other fold stays closed.
        let out = run(&ctx, Vec::new(), &mut |ui| {
            record(true).show(ui, 300.0);
        });
        let shown = names(&out);
        assert!(
            shown.iter().any(|t| t.contains("▾ description")),
            "{shown:?}"
        );
        assert!(
            shown.iter().any(|t| t.contains("BODY_PARAGRAPH")),
            "{shown:?}"
        );
        assert!(!shown.iter().any(|t| t.contains("NOTE_ONE")), "{shown:?}");
        // Clicking a fold's label names it; clicking the title selects.
        let mut rects = Vec::new();
        let out = run(&ctx, Vec::new(), &mut |ui| {
            record(false).show(ui, 300.0);
        });
        for (t, r, _) in texts(&out) {
            if t.contains("▸ notes") || t == "Make fleet rows readable" {
                rects.push((t, r));
            }
        }
        for (t, r) in rects {
            let mut got = (None, false);
            for pressed in [true, false] {
                let events = vec![
                    egui::Event::PointerMoved(r.center()),
                    egui::Event::PointerButton {
                        pos: r.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                run(&ctx, events, &mut |ui| {
                    let resp = record(false).show(ui, 300.0);
                    if resp.toggled.is_some() || resp.title_clicked {
                        got = (resp.toggled.clone(), resp.title_clicked);
                    }
                });
            }
            if t.contains("notes") {
                assert_eq!(got, (Some("notes".to_string()), false), "{t}");
            } else {
                assert_eq!(got, (None, true), "{t}");
            }
        }
    }

    #[test]
    fn measuring_a_card_leaves_the_ids_after_it_alone_and_its_folds_inside_it() {
        let ctx = egui::Context::default();
        let mut same = false;
        run(&ctx, Vec::new(), &mut |ui| {
            let before = ui.next_auto_id();
            let _ = record(true).height(ui, 300.0);
            let _ = record(false).height(ui, 300.0);
            same = ui.next_auto_id() == before;
        });
        assert!(same, "measuring moved the next auto id");
        // An open fold's body stays inside the card.
        // One-letter words: lines filled to within a letter of the width.
        let long = "i ".repeat(200);
        let long = long.trim_end();
        let mut card_rect = egui::Rect::NOTHING;
        let out = run(&ctx, Vec::new(), &mut |ui| {
            card_rect = Card::new("t")
                .fold(
                    "f",
                    "body",
                    "",
                    vec![WrapText::new().sans(long, 11.0, TEXT)],
                    true,
                )
                .show(ui, 300.0)
                .response
                .rect;
        });
        let body = texts(&out)
            .into_iter()
            .find(|(s, _, _)| s == long)
            .map(|(_, r, _)| r)
            .expect("the body is drawn");
        assert!(
            body.max.x <= card_rect.max.x - f32::from(PAD) + 0.5,
            "{body:?} runs past the card's padding {card_rect:?}"
        );
        assert!(
            card_rect.width() <= 300.5,
            "the body widened the card: {card_rect:?}"
        );
    }

    #[test]
    fn an_actions_tip_shows_only_while_it_is_off() {
        let ctx = egui::Context::default();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let card = || {
            Card::new("t")
                .action_tip("On", true, "TIP_ON")
                .action_tip("Off", false, "TIP_OFF")
        };
        let out = run(&ctx, Vec::new(), &mut |ui| {
            card().show(ui, 300.0);
        });
        let at = |out: &egui::FullOutput, t: &str| {
            texts(out)
                .into_iter()
                .find(|(s, _, _)| s == t)
                .map(|(_, r, _)| r.center())
                .expect("a button")
        };
        let (on, off) = (at(&out, "On"), at(&out, "Off"));
        let hovered = |pos: egui::Pos2| {
            let mut shown = Vec::new();
            for _ in 0..3 {
                let out = run(&ctx, vec![egui::Event::PointerMoved(pos)], &mut |ui| {
                    card().show(ui, 300.0);
                });
                shown = texts(&out)
                    .into_iter()
                    .map(|(s, _, _)| s)
                    .collect::<Vec<_>>();
            }
            shown
        };
        let over_off = hovered(off);
        assert!(over_off.iter().any(|t| t == "TIP_OFF"), "{over_off:?}");
        let over_on = hovered(on);
        assert!(!over_on.iter().any(|t| t == "TIP_ON"), "{over_on:?}");
    }

    #[test]
    fn a_cards_measured_height_is_the_height_it_is_drawn_at() {
        let ctx = egui::Context::default();
        for open in [false, true] {
            let mut measured = 0.0;
            let mut drawn = 0.0;
            run(&ctx, Vec::new(), &mut |ui| {
                measured = record(open).height(ui, 300.0);
                drawn = record(open).show(ui, 300.0).response.rect.height();
            });
            assert!(
                (measured - drawn).abs() < 0.5,
                "open {open}: {measured} vs {drawn}"
            );
        }
        let (mut closed, mut open) = (0.0, 0.0);
        run(&ctx, Vec::new(), &mut |ui| {
            closed = record(false).height(ui, 300.0);
            open = record(true).height(ui, 300.0);
        });
        assert!(
            open > closed + 8.0,
            "an open fold adds its body: {closed} -> {open}"
        );
    }

    #[test]
    fn the_grid_fills_its_width_and_drops_to_one_column_when_narrow() {
        assert_eq!(grid_columns(1000.0, 240.0), (4, 244.0));
        assert_eq!(grid_columns(500.0, 240.0), (2, 246.0));
        assert_eq!(grid_columns(487.0, 240.0), (1, 487.0));
        assert_eq!(grid_columns(100.0, 240.0), (1, 100.0));

        let ctx = egui::Context::default();
        let mut rects = Vec::new();
        run(&ctx, Vec::new(), &mut |ui| {
            let cards = (0..3)
                .map(|i| Card::new(format!("c{i}")).kv("k", "v"))
                .collect();
            rects = grid(ui, 500.0, 240.0, cards)
                .into_iter()
                .map(|r| r.response.rect)
                .collect();
        });
        assert_eq!(rects.len(), 3);
        // Two on the first row, side by side; the third wraps under the first.
        assert!((rects[0].min.y - rects[1].min.y).abs() < 0.5);
        assert!(rects[1].min.x > rects[0].max.x);
        assert!(rects[2].min.y > rects[0].max.y);
        assert!((rects[2].min.x - rects[0].min.x).abs() < 0.5);
        assert!((rects[1].max.x - rects[0].min.x - 500.0).abs() < 1.0);
    }

    #[test]
    fn draw_bar_paints_exact_proportional_fill_without_minimum_floor() {
        let ctx = egui::Context::default();
        let fill_col = egui::Color32::from_rgb(0x6e, 0xc6, 0xff);
        let out = run(&ctx, Vec::new(), &mut |ui| {
            draw_bar(ui, 100.0, 0.01, fill_col);
            draw_bar(ui, 100.0, 0.0, fill_col);
        });
        let mut tracks = Vec::new();
        let mut fills = Vec::new();
        fn walk(
            shape: &egui::epaint::Shape,
            fill_col: egui::Color32,
            tracks: &mut Vec<egui::Rect>,
            fills: &mut Vec<egui::Rect>,
        ) {
            match shape {
                egui::epaint::Shape::Rect(r) if r.fill == BAR_TRACK_BG => tracks.push(r.rect),
                egui::epaint::Shape::Rect(r) if r.fill == fill_col => fills.push(r.rect),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, fill_col, tracks, fills);
                    }
                }
                _ => {}
            }
        }
        for cs in &out.shapes {
            walk(&cs.shape, fill_col, &mut tracks, &mut fills);
        }
        assert_eq!(tracks.len(), 2, "expected 2 bar tracks");
        assert_eq!(fills.len(), 1, "0% bar must paint track only, no fill");
        assert!(
            (fills[0].width() - 1.0).abs() < 1e-4,
            "1% of 100 px bar must paint 1.0 px fill, got {} px",
            fills[0].width()
        );
    }
}
