//! Wrap-first panel text: the one way panels lay out words (t85, decision d18, 2026-12-05:
//! "things need to be more readable for me to be able to act on it").
//!
//! [`WrapText`] flows its text word-wrapped to the width it is given, sans by default, with
//! monospace spans for ids, paths, numbers and code, and pills (a padded span on a fill) for
//! states and tags. A row of it grows in height rather than clipping or eliding. A token wider
//! than the whole line (a long path, id or URL) is the only thing broken inside a word.
//! [`WrapText::structural`] is the exception, for the few places a single line is the layout
//! (tab labels, one-line chips, the topbar): it elides with `…` and shows the whole text on
//! hover. Every structural use says why in a comment where it is made.
//!
//! [`show_wrapped_rows`] is `ScrollArea::show_rows` for rows of differing heights: lists whose
//! rows wrap still draw only the rows in view.

use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat, TextWrapping};

/// The narrowest a wrapping box is laid out at. A zero, negative or NaN width would put a
/// glyph per line and grow without bound; this keeps a squeezed box short and readable.
pub(crate) const MIN_WRAP_W: f32 = 24.0;

/// Horizontal padding inside a pill, in spaces of its own font.
const PILL_PAD: &str = "\u{2009}";

/// Which face a span is set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Face {
    /// Prose, labels, titles: the panels' sans (`FontFamily::Proportional`).
    Sans,
    /// Ids, paths, numbers and code (`FontFamily::Monospace`).
    Mono,
}

#[derive(Clone, Debug)]
struct Span {
    text: String,
    face: Face,
    size: f32,
    color: egui::Color32,
    background: egui::Color32,
    strike: bool,
}

/// Text that wraps at word boundaries to the width it is laid out at (module docs).
#[derive(Clone, Debug, Default)]
pub(crate) struct WrapText {
    spans: Vec<Span>,
    structural: bool,
}

impl WrapText {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Appends `text` in `face` at `size` px and `color`.
    pub(crate) fn span(
        mut self,
        text: impl Into<String>,
        face: Face,
        size: f32,
        color: egui::Color32,
    ) -> Self {
        let text = text.into();
        if !text.is_empty() {
            self.spans.push(Span {
                text,
                face,
                size,
                color,
                background: egui::Color32::TRANSPARENT,
                strike: false,
            });
        }
        self
    }

    pub(crate) fn sans(self, text: impl Into<String>, size: f32, color: egui::Color32) -> Self {
        self.span(text, Face::Sans, size, color)
    }

    pub(crate) fn mono(self, text: impl Into<String>, size: f32, color: egui::Color32) -> Self {
        self.span(text, Face::Mono, size, color)
    }

    /// Appends a pill: `text` in mono on a `bg` fill, padded, then a gap. The fill follows the
    /// text when the pill wraps, so a long one stays readable instead of being cut.
    pub(crate) fn pill(
        mut self,
        text: impl Into<String>,
        size: f32,
        fg: egui::Color32,
        bg: egui::Color32,
    ) -> Self {
        let text = text.into();
        if text.is_empty() {
            return self;
        }
        self.spans.push(Span {
            text: format!("{PILL_PAD}{text}{PILL_PAD}"),
            face: Face::Mono,
            size,
            color: fg,
            background: bg,
            strike: false,
        });
        self.space(size)
    }

    /// Appends a word gap in the size of the text around it.
    pub(crate) fn space(self, size: f32) -> Self {
        self.span(" ", Face::Sans, size, egui::Color32::TRANSPARENT)
    }

    /// Strikes through the last span (an abandoned event, a retired id).
    pub(crate) fn strike(mut self) -> Self {
        if let Some(last) = self.spans.last_mut() {
            last.strike = true;
        }
        self
    }

    /// One line that elides with `…`, the whole text on hover ([`Self::show`]). Only for a
    /// place where a single line is the layout; say why where it is used.
    pub(crate) fn structural(mut self) -> Self {
        self.structural = true;
        self
    }

    /// The whole text, as it reads (pills without their padding).
    pub(crate) fn text(&self) -> String {
        self.spans
            .iter()
            .map(|s| s.text.trim_matches(PILL_PAD.chars().next().unwrap_or(' ')))
            .collect()
    }

    /// The layout job for `width`: word wrap (egui breaks inside a token only when the token
    /// alone is wider than the line), or one eliding line when structural.
    pub(crate) fn job(&self, width: f32) -> LayoutJob {
        let mut job = LayoutJob::default();
        for span in &self.spans {
            let font_id = match span.face {
                Face::Sans => egui::FontId::proportional(span.size),
                Face::Mono => egui::FontId::monospace(span.size),
            };
            let format = TextFormat {
                font_id,
                color: span.color,
                background: span.background,
                strikethrough: if span.strike {
                    egui::Stroke::new(1.0, span.color)
                } else {
                    egui::Stroke::NONE
                },
                valign: egui::Align::Center,
                ..TextFormat::default()
            };
            job.append(&span.text, 0.0, format);
        }
        job.wrap = if self.structural {
            TextWrapping {
                max_width: structural_width(width),
                max_rows: 1,
                break_anywhere: true,
                overflow_character: Some('…'),
            }
        } else {
            TextWrapping {
                max_width: wrap_width(width),
                max_rows: usize::MAX,
                break_anywhere: false,
                overflow_character: None,
            }
        };
        job
    }

    pub(crate) fn galley(&self, ui: &egui::Ui, width: f32) -> Arc<egui::Galley> {
        self.layout(ui.painter(), width)
    }

    /// [`Self::galley`] for painter-drawn chrome (no `Ui` at hand).
    pub(crate) fn layout(&self, painter: &egui::Painter, width: f32) -> Arc<egui::Galley> {
        painter.layout_job(self.job(width))
    }

    /// The height this text takes at `width` (for rows sized before they are drawn).
    pub(crate) fn height(&self, ui: &egui::Ui, width: f32) -> f32 {
        self.galley(ui, width).size().y
    }

    /// Lays the text out at `width`, allocates its size (the hit area follows the wrapped
    /// height) and paints it. A structural line that was cut shows the whole text on hover.
    pub(crate) fn show(self, ui: &mut egui::Ui, width: f32) -> egui::Response {
        let galley = self.galley(ui, width);
        let (rect, response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
        let elided = galley.elided;
        if ui.is_rect_visible(rect) {
            ui.painter()
                .galley(rect.min, galley, egui::Color32::PLACEHOLDER);
        }
        if elided {
            response.on_hover_text(self.text())
        } else {
            response
        }
    }
}

/// Structural, for painter-drawn chrome that needs the string itself (a button's label, a
/// bar's one line): `text` in `font` elided with `…` to fit `max_w`, or whole when it fits;
/// empty when `max_w` leaves no room. Callers say why their line is structural, and show
/// the whole text on hover where the line can be cut.
pub(crate) fn elide_line(
    painter: &egui::Painter,
    text: &str,
    font: &egui::FontId,
    max_w: f32,
) -> String {
    if text.is_empty() || max_w.is_nan() || max_w <= 4.0 {
        return String::new();
    }
    let face = if font.family == egui::FontFamily::Monospace {
        Face::Mono
    } else {
        Face::Sans
    };
    let galley = WrapText::new()
        .span(text, face, font.size, egui::Color32::WHITE)
        .structural()
        .layout(painter, max_w);
    if !galley.elided {
        return text.to_string();
    }
    galley
        .rows
        .first()
        .map(|row| row.glyphs.iter().map(|g| g.chr).collect())
        .unwrap_or_default()
}

/// The width a wrapping box is laid out at: `width`, unless it is not a usable width.
pub(crate) fn wrap_width(width: f32) -> f32 {
    if width.is_nan() {
        MIN_WRAP_W
    } else {
        width.max(MIN_WRAP_W)
    }
}

fn structural_width(width: f32) -> f32 {
    if width.is_nan() {
        0.0
    } else {
        width.max(0.0)
    }
}

/// A vertical scroll list of rows of differing heights that lays out only the rows in view:
/// `heights[i]` is row `i`'s height and `add_row(ui, i)` must allocate exactly that (plus
/// nothing else); rows are `gap` apart. Ids stay stable as the view scrolls
/// (`skip_ahead_auto_ids`), as in `ScrollArea::show_rows`.
pub(crate) fn show_wrapped_rows(
    ui: &mut egui::Ui,
    area: egui::ScrollArea,
    heights: &[f32],
    gap: f32,
    mut add_row: impl FnMut(&mut egui::Ui, usize),
) -> egui::scroll_area::ScrollAreaOutput<()> {
    let total = rows_total_height(heights, gap);
    area.show_viewport(ui, |ui, viewport| {
        ui.set_height(total);
        let (first, top) = first_row_in_view(heights, gap, viewport.min.y);
        let rect = egui::Rect::from_x_y_ranges(
            ui.max_rect().x_range(),
            (ui.max_rect().top() + top)..=(ui.max_rect().top() + total.max(top)),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.spacing_mut().item_spacing.y = gap;
            ui.skip_ahead_auto_ids(first);
            let mut y = top;
            for (i, h) in heights.iter().enumerate().skip(first) {
                if y > viewport.max.y {
                    break;
                }
                add_row(ui, i);
                y += h + gap;
            }
        });
    })
}

/// The height of `heights` laid out `gap` apart.
pub(crate) fn rows_total_height(heights: &[f32], gap: f32) -> f32 {
    let sum: f32 = heights.iter().map(|h| h.max(0.0)).sum();
    (sum + gap * heights.len().saturating_sub(1) as f32).max(0.0)
}

/// The first row whose bottom is at or below `y`, and that row's top.
fn first_row_in_view(heights: &[f32], gap: f32, y: f32) -> (usize, f32) {
    let mut top = 0.0;
    for (i, h) in heights.iter().enumerate() {
        if top + h.max(0.0) >= y {
            return (i, top);
        }
        top += h.max(0.0) + gap;
    }
    (heights.len(), top)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> egui::Context {
        let ctx = egui::Context::default();
        crate::ui::configure_wall_context(&ctx, &glyph_config::settings().wall);
        // `set_fonts` takes effect from the next pass: run one so the wall's fonts are in.
        frame(&ctx, |_| ());
        ctx
    }

    /// Runs `f` in a frame and returns what it gave back.
    fn frame<R>(ctx: &egui::Context, mut f: impl FnMut(&mut egui::Ui) -> R) -> R {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut got = None;
        let mut out = ctx.run_ui(raw, |ui| got = Some(f(ui)));
        // Nothing applies the font atlas here; epaint asserts (debug) that a delta is
        // applied or cleared before it is dropped.
        out.textures_delta.clear();
        got.expect("the frame ran")
    }

    /// The text of each laid-out line, trailing spaces dropped.
    fn lines(galley: &egui::Galley) -> Vec<String> {
        galley
            .rows
            .iter()
            .map(|row| {
                let line: String = row.glyphs.iter().map(|g| g.chr).collect();
                line.trim_end().to_string()
            })
            .collect()
    }

    const TEXT: egui::Color32 = egui::Color32::WHITE;

    #[test]
    fn wraps_between_words_and_never_inside_one_that_fits() {
        let ctx = ctx();
        let prose = "the reviewer asked for one more pass over the fleet panel before it lands";
        let galley = frame(&ctx, |ui| {
            WrapText::new().sans(prose, 12.0, TEXT).galley(ui, 120.0)
        });
        let got = lines(&galley);
        assert!(got.len() > 2, "it wraps at 120 px: {got:?}");
        assert!(!galley.elided);
        // Every line is whole words, and together they are the text.
        let words: Vec<&str> = prose.split(' ').collect();
        for line in &got {
            for w in line.split(' ') {
                assert!(words.contains(&w), "{w:?} is a piece of a word: {got:?}");
            }
        }
        assert_eq!(got.join(" "), prose);
    }

    #[test]
    fn breaks_a_token_only_when_it_alone_is_wider_than_the_line() {
        let ctx = ctx();
        let path = "/home/user/project/crates/wall-ui/src/panels/docked/fleet/decisions.rs";
        let galley = frame(&ctx, |ui| {
            WrapText::new()
                .sans("see ", 12.0, TEXT)
                .mono(path, 11.0, TEXT)
                .galley(ui, 150.0)
        });
        let got = lines(&galley);
        // `see` stands alone; the path, wider than any line, breaks inside itself and
        // loses no character.
        assert_eq!(got[0], "see", "{got:?}");
        assert!(got.len() > 2, "{got:?}");
        assert_eq!(got[1..].concat(), path);
        assert!(!galley.elided);
    }

    #[test]
    fn structural_mode_elides_one_line_and_hovers_the_whole_text() {
        let ctx = ctx();
        let long = "a tab label far too long for the room it is given here";
        let (galley, text) = frame(&ctx, |ui| {
            let t = WrapText::new().sans(long, 12.0, TEXT).structural();
            (t.galley(ui, 90.0), t.text())
        });
        assert_eq!(galley.rows.len(), 1);
        assert!(galley.elided, "cut to one line");
        assert!(galley.size().x <= 90.0 + 0.5, "{}", galley.size().x);
        assert_eq!(text, long, "the hover text is whole");
        // Wrapping text never elides, at any width.
        let wrapped = frame(&ctx, |ui| {
            WrapText::new().sans(long, 12.0, TEXT).galley(ui, 90.0)
        });
        assert!(!wrapped.elided);
        assert!(wrapped.rows.len() > 1);
    }

    #[test]
    fn a_cut_structural_line_shows_its_whole_text_on_hover() {
        let ctx = ctx();
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let long = "a chip far too long for the room it is given";
        let shapes_with = |pointer: Option<egui::Pos2>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(800.0, 600.0),
                )),
                events: pointer.map(egui::Event::PointerMoved).into_iter().collect(),
                ..egui::RawInput::default()
            };
            let mut rect = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(raw, |ui| {
                rect = WrapText::new()
                    .sans(long, 12.0, TEXT)
                    .structural()
                    .show(ui, 80.0)
                    .rect;
            });
            out.textures_delta.clear();
            let texts: Vec<String> = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some(t.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            (rect, texts)
        };
        let (rect, _) = shapes_with(None);
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = shapes_with(Some(rect.center())).1;
        }
        // The cut line (a galley keeps its whole text even when elided) and, on hover, a
        // tooltip with the whole text: two; with the pointer away, the line alone.
        let count = |texts: &[String]| texts.iter().filter(|t| *t == long).count();
        assert_eq!(count(&shown), 2, "{shown:?}");
        let mut away = Vec::new();
        for _ in 0..3 {
            away = shapes_with(Some(egui::pos2(700.0, 500.0))).1;
        }
        assert_eq!(count(&away), 1, "{away:?}");
    }

    #[test]
    fn keycaps_draw_in_both_faces() {
        // egui draws a char from the first face of its family that has it. Each family of
        // the wall's chain must have a face with each keycap. (egui's own `has_glyph` cannot
        // say: it reads "no glyph" for any char of the face that also holds its replacement
        // glyph `◻`, which here is the face with the keycaps.)
        let fonts = crate::ui::wall_font_definitions().expect("bundled wall fonts");
        let covers = |family: &egui::FontFamily, c: char| {
            fonts.families[family].iter().any(|name| {
                fonts.font_data.get(name).is_some_and(|data| {
                    ttf_parser::Face::parse(&data.font, data.index)
                        .is_ok_and(|face| face.glyph_index(c).is_some())
                })
            })
        };
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            for c in ['⇧', '⌥', '⌃', '⌘', '↵', '⌫'] {
                assert!(covers(&family, c), "no face of {family:?} has {c:?}");
            }
            // The check sees a missing glyph: U+0378 is unassigned.
            assert!(!covers(&family, '\u{0378}'), "{family:?}");
        }
        // And a keycap lays out as itself, not dropped or replaced by text.
        let ctx = ctx();
        let galley = frame(&ctx, |ui| {
            WrapText::new()
                .sans("press ⌘K", 12.0, TEXT)
                .galley(ui, 200.0)
        });
        assert_eq!(lines(&galley), ["press ⌘K"]);
    }

    #[test]
    fn odd_widths_and_texts_stay_bounded() {
        let ctx = ctx();
        let word = "supercalifragilistic";
        for width in [0.0, -5.0, f32::NAN, 1.0] {
            let g = frame(&ctx, |ui| {
                WrapText::new().sans(word, 12.0, TEXT).galley(ui, width)
            });
            assert!(
                g.rows.len() < word.len(),
                "width {width}: {} rows for one word",
                g.rows.len()
            );
            let s = frame(&ctx, |ui| {
                WrapText::new()
                    .sans(word, 12.0, TEXT)
                    .structural()
                    .galley(ui, width)
            });
            assert!(s.rows.len() <= 1, "width {width}");
        }
        let empty = frame(&ctx, |ui| WrapText::new().galley(ui, 200.0));
        assert!(empty.size().x <= 0.5, "{:?}", empty.size());
        // Emoji and CJK wrap without splitting a char, and lose none.
        let mixed = "状态 ok 🙂 读取 done 東京 タスク 完了 👍🏽 next";
        let g = frame(&ctx, |ui| {
            WrapText::new().sans(mixed, 12.0, TEXT).galley(ui, 60.0)
        });
        assert!(g.rows.len() > 1);
        assert_eq!(g.text(), mixed);
    }

    #[test]
    fn a_pill_reads_as_its_text_and_wraps_with_the_row() {
        let ctx = ctx();
        let t = WrapText::new()
            .pill("review", 10.0, TEXT, egui::Color32::DARK_BLUE)
            .sans("ready to land after one more look", 12.0, TEXT);
        assert_eq!(t.text(), "review ready to land after one more look");
        let g = frame(&ctx, |ui| t.galley(ui, 110.0));
        assert!(g.rows.len() > 1 && !g.elided);
        assert_eq!(lines(&g).join(" ").replace('\u{2009}', ""), t.text());
    }

    #[test]
    fn elide_line_keeps_what_fits_and_cuts_what_does_not() {
        let ctx = ctx();
        let font = egui::FontId::monospace(11.0);
        let (fits, cut, none, chars) = frame(&ctx, |ui| {
            let p = ui.painter();
            (
                elide_line(p, "all actions 12", &font, 400.0),
                elide_line(
                    p,
                    "▾ a filter label far too long for this button",
                    &font,
                    90.0,
                ),
                elide_line(p, "anything", &font, 2.0),
                elide_line(
                    p,
                    "状态读取東京タスク完了状态读取東京タスク完了",
                    &font,
                    60.0,
                ),
            )
        });
        assert_eq!(fits, "all actions 12");
        assert!(
            cut.ends_with('…') && cut.starts_with("▾ a filter"),
            "{cut:?}"
        );
        let w = frame(&ctx, |ui| {
            ui.painter()
                .layout_no_wrap(cut.clone(), font.clone(), TEXT)
                .size()
                .x
        });
        assert!(w <= 90.5, "{cut:?} is {w} px");
        assert_eq!(none, "");
        // Cut between chars, never inside one.
        assert!(chars.ends_with('…'));
        assert!(
            "状态读取東京タスク完了状态读取東京タスク完了".starts_with(chars.trim_end_matches('…'))
        );
    }

    #[test]
    fn rows_in_view_follow_their_heights() {
        let heights = [30.0, 60.0, 30.0, 90.0];
        assert_eq!(rows_total_height(&heights, 4.0), 210.0 + 12.0);
        assert_eq!(rows_total_height(&[], 4.0), 0.0);
        assert_eq!(first_row_in_view(&heights, 4.0, 0.0), (0, 0.0));
        assert_eq!(first_row_in_view(&heights, 4.0, 40.0), (1, 34.0));
        assert_eq!(first_row_in_view(&heights, 4.0, 93.0), (1, 34.0));
        assert_eq!(first_row_in_view(&heights, 4.0, 99.0), (2, 98.0));
        assert_eq!(first_row_in_view(&heights, 4.0, 1000.0), (4, 226.0));
    }
}
