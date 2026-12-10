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

use agent_wire::text::is_unsafe_display_char;

use egui::text::{LayoutJob, TextFormat, TextWrapping};

/// The narrowest a wrapping box is laid out at. A zero, negative or NaN width would put a
/// glyph per line and grow without bound; this keeps a squeezed box short and readable.
pub(crate) const MIN_WRAP_W: f32 = 24.0;

/// Horizontal padding inside a pill: a no-break space, the one space egui never breaks a
/// line at, so a line cannot end on a pill's padding.
const PILL_PAD: char = '\u{A0}';

/// Upper bound on detail text bodies so an enormous note or task body never stalls layout.
pub(crate) const MAX_DETAIL_CHARS: usize = 8192;

fn clean_with_mode(raw: &str, flatten_breaks: bool) -> String {
    let sanitized = super::keycaps_for_fonts(raw);
    let mut out = String::with_capacity(sanitized.len().min(MAX_DETAIL_CHARS));
    let mut count = 0usize;
    let mut truncated = false;
    for c in sanitized.chars() {
        if is_unsafe_display_char(c) {
            continue;
        }
        if count >= MAX_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(if flatten_breaks && matches!(c, '\n' | '\t') {
            ' '
        } else {
            c
        });
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Sanitize untrusted multiline text for display: strips control/bidi characters and caps
/// total length. Keycaps (`⇧⌥⌃⌘`) stay when the wall's fonts loaded (they draw them; the
/// `panels::text` tests), and are spelled out when they did not (`keycaps_for_fonts`).
pub(crate) fn clean_text(raw: &str) -> String {
    clean_with_mode(raw, false)
}

/// Sanitize an untrusted string for a wrapping row: [`clean_text`] (capped at
/// [`MAX_DETAIL_CHARS`]) with line breaks and tabs as spaces, so a row reads as one paragraph.
pub(crate) fn clean_line(raw: &str) -> String {
    clean_with_mode(raw, true)
}

/// Which face a span is set in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Face {
    /// Prose, labels, titles: the panels' sans (`FontFamily::Proportional`).
    Sans,
    /// Ids, paths, numbers and code (`FontFamily::Monospace`).
    Mono,
    /// Titles: DejaVu Sans Bold (`ui::bold_family`), the sans where the wall's fonts are not
    /// installed.
    Bold,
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

    pub(crate) fn bold(self, text: impl Into<String>, size: f32, color: egui::Color32) -> Self {
        self.span(text, Face::Bold, size, color)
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the panels t96's cut 2 moves (tabs, chips, the topbar) build structural lines"
        )
    )]
    pub(crate) fn structural(mut self) -> Self {
        self.structural = true;
        self
    }

    /// The whole text, as it reads (pills without their padding).
    pub(crate) fn text(&self) -> String {
        self.spans
            .iter()
            .map(|s| {
                if s.background == egui::Color32::TRANSPARENT {
                    s.text.as_str()
                } else {
                    s.text.trim_matches(PILL_PAD)
                }
            })
            .collect()
    }

    /// The text as laid out (pills with their padding).
    fn raw_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// The first `chars` chars of the text, then `…`, on one line (a structural cut snapped
    /// to a grapheme boundary).
    fn cut_to(&self, chars: usize) -> Self {
        let mut left = chars;
        let mut spans = Vec::new();
        for span in &self.spans {
            if left == 0 {
                break;
            }
            let n = span.text.chars().count();
            let mut kept = span.clone();
            if n > left {
                kept.text = span.text.chars().take(left).collect();
            }
            left -= n.min(left);
            spans.push(kept);
        }
        if let Some(last) = spans.last_mut() {
            last.text.push('…');
        }
        Self {
            spans,
            structural: false,
        }
    }

    /// A copy whose tokens wider than `max_w` are cut into lines at grapheme boundaries: egui
    /// would break them anywhere, between a base char and its combining mark or emoji
    /// modifier. `None` when no token is that wide (the common case, measured only when a
    /// token could be).
    fn with_long_tokens_split(&self, painter: &egui::Painter, max_w: f32) -> Option<Self> {
        let bold_ok = bold_available(painter.ctx());
        use unicode_segmentation::UnicodeSegmentation as _;
        if !max_w.is_finite() {
            return None;
        }
        let mut out = self.clone();
        let mut changed = false;
        // Whether text came before this span's: a token at the very start needs no break.
        let mut started = false;
        for span in &mut out.spans {
            let font = face_font(span.face, span.size, bold_ok);
            // No glyph is wider than ~1.2 em: a token shorter than this fits for certain.
            let surely_fits = (max_w / (span.size * 1.2)).floor() as usize;
            let mut text = String::with_capacity(span.text.len());
            // Tokens as egui's word wrap sees them: runs between whitespace, a no-break
            // space (a pill's padding) inside its token.
            for word in span
                .text
                .split_inclusive(|c: char| c.is_whitespace() && c != '\u{A0}')
            {
                // Measured without the whitespace after it, which egui lets hang past a line.
                let token = word.trim_end_matches(|c: char| c.is_whitespace() && c != '\u{A0}');
                let long = token.chars().count() > surely_fits
                    && !token.is_empty()
                    && painter
                        .layout_no_wrap(token.to_string(), font.clone(), egui::Color32::WHITE)
                        .size()
                        .x
                        > max_w;
                if !long {
                    text.push_str(word);
                    continue;
                }
                changed = true;
                // It starts its own line, so its first piece never has to share one (egui
                // would break there at a char, inside a cluster, without a space before it).
                if (started || !text.is_empty()) && !text.ends_with('\n') {
                    text.push('\n');
                }
                // A little slack for kerning between graphemes measured one by one.
                let budget = max_w * 0.97;
                let mut line_w = 0.0;
                for g in word.graphemes(true) {
                    let w = painter
                        .layout_no_wrap(g.to_string(), font.clone(), egui::Color32::WHITE)
                        .size()
                        .x;
                    if line_w > 0.0 && line_w + w > budget {
                        text.push('\n');
                        line_w = 0.0;
                    }
                    text.push_str(g);
                    line_w += w;
                }
            }
            started |= !text.is_empty();
            span.text = text;
        }
        changed.then_some(out)
    }

    /// The layout job for `width`: word wrap (egui breaks inside a token only when the token
    /// alone is wider than the line), or one eliding line when structural.
    pub(crate) fn job(&self, width: f32, bold_ok: bool) -> LayoutJob {
        let mut job = LayoutJob::default();
        for span in &self.spans {
            let font_id = face_font(span.face, span.size, bold_ok);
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
        if self.structural {
            return self.layout_cut(painter, width).0;
        }
        match self.with_long_tokens_split(painter, wrap_width(width)) {
            Some(split) => painter.layout_job(split.job(width, bold_available(painter.ctx()))),
            None => painter.layout_job(self.job(width, bold_available(painter.ctx()))),
        }
    }

    /// A structural line at `width` and whether it was cut. The cut falls between grapheme
    /// clusters (egui's elision cuts between chars, which can strip a combining mark or an
    /// emoji's modifier from the last one kept).
    pub(crate) fn layout_cut(
        &self,
        painter: &egui::Painter,
        width: f32,
    ) -> (Arc<egui::Galley>, bool) {
        let mut line = self.clone();
        line.structural = true;
        let galley = painter.layout_job(line.job(width, bold_available(painter.ctx())));
        if !galley.elided {
            return (galley, false);
        }
        let kept = galley.rows.first().map_or(0, |row| {
            let n = row.glyphs.len();
            if row.glyphs.last().is_some_and(|g| g.chr == '…') {
                n - 1
            } else {
                n
            }
        });
        let snapped = snap_to_grapheme(&self.raw_text(), kept);
        if snapped == kept {
            return (galley, true);
        }
        let mut job = self
            .cut_to(snapped)
            .job(f32::INFINITY, bold_available(painter.ctx()));
        job.wrap.max_rows = 1;
        (painter.layout_job(job), true)
    }

    /// The height this text takes at `width` (for rows sized before they are drawn).
    pub(crate) fn height(&self, ui: &egui::Ui, width: f32) -> f32 {
        self.galley(ui, width).size().y
    }

    /// Lays the text out at `width`, allocates its size (the hit area follows the wrapped
    /// height) and paints it. A structural line that was cut shows the whole text on hover.
    pub(crate) fn show(self, ui: &mut egui::Ui, width: f32) -> egui::Response {
        let (galley, elided) = if self.structural {
            self.layout_cut(ui.painter(), width)
        } else {
            (self.galley(ui, width), false)
        };
        let (rect, response) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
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
    let (galley, cut) = WrapText::new()
        .span(text, face, font.size, egui::Color32::WHITE)
        .layout_cut(painter, max_w);
    if !cut {
        return text.to_string();
    }
    galley
        .rows
        .first()
        .map(|row| row.glyphs.iter().map(|g| g.chr).collect())
        .unwrap_or_default()
}

/// The largest grapheme boundary at or before `chars` chars into `text`, in chars.
fn snap_to_grapheme(text: &str, chars: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    let mut at = 0usize;
    for g in text.graphemes(true) {
        let n = g.chars().count();
        if at + n > chars {
            break;
        }
        at += n;
    }
    at
}

/// The font a span of `face` is set in; a bold span is the sans where the bold family is not
/// registered (a context without the wall's fonts).
fn face_font(face: Face, size: f32, bold_ok: bool) -> egui::FontId {
    match face {
        Face::Sans => egui::FontId::proportional(size),
        Face::Mono => egui::FontId::monospace(size),
        Face::Bold if bold_ok => egui::FontId::new(size, crate::ui::bold_family()),
        Face::Bold => egui::FontId::proportional(size),
    }
}

/// Whether `ctx` has the wall's bold family (egui panics on a family it was not given).
fn bold_available(ctx: &egui::Context) -> bool {
    let family = crate::ui::bold_family();
    ctx.fonts(|f| f.definitions().families.contains_key(&family))
}

/// Structural, for painter-drawn lines that keep their galley: `text` in `font` and `color`
/// on one line, elided with `…` (between grapheme clusters) to fit `max_w`, and whether it was
/// cut, so the caller can show the whole text on hover. Callers say why their line is
/// structural.
pub(crate) fn elide_galley(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    max_w: f32,
) -> (Arc<egui::Galley>, bool) {
    let text = super::keycaps_for_fonts(text);
    if max_w.is_nan() || max_w <= 8.0 {
        return (
            painter.layout_no_wrap(text.into_owned(), font, color),
            false,
        );
    }
    let face = if font.family == egui::FontFamily::Monospace {
        Face::Mono
    } else if font.family == crate::ui::bold_family() {
        Face::Bold
    } else {
        Face::Sans
    };
    WrapText::new()
        .span(text.into_owned(), face, font.size, color)
        .layout_cut(painter, max_w)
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

/// A key for a row's content (or a list's generation): the hash of its `Debug` form. Rows
/// whose key is unchanged keep their measured height.
pub(crate) fn content_key(parts: &impl std::fmt::Debug) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{parts:?}").hash(&mut h);
    h.finish()
}

/// A row's key from the fields that decide its height (`write` hashes them), cheap to
/// recompute for every row at each refresh: no formatting. Include what identifies the row,
/// so two identical rows keep separate keys (the anchor follows the right one).
pub(crate) fn row_key(write: impl FnOnce(&mut std::collections::hash_map::DefaultHasher)) -> u64 {
    use std::hash::Hasher as _;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    write(&mut h);
    h.finish()
}

/// The measured heights of a list's wrapping rows at one width, each kept with the key of
/// the row's content ([`content_key`]): when the list changes ([`Self::sync`] with a new
/// generation: a refresh, a filter, a fold opened), a row whose key is unchanged keeps its
/// height, and only changed rows are measured again. A row not yet measured counts as the
/// mean of those measured (or the caller's estimate before any is). So a frame builds and
/// lays out only the rows in view, however long the list. The row at the top of the view is
/// anchored by its key: when heights above it change, or the list changes under it, the
/// scroll offset moves with it.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowHeights {
    width: f32,
    generation: Option<u64>,
    keys: Vec<u64>,
    heights: Vec<Option<f32>>,
    measured_sum: f32,
    measured_n: usize,
    /// The first row in view at the end of the last frame (its key), and its top.
    anchor: Option<(u64, f32)>,
    /// The scroll offset and the view's height at the end of the last frame.
    last_offset: f32,
    view_h: f32,
    /// How far the content above the anchor grew since it was taken: the next frame's
    /// offset moves by this, so the rows in view stay where they were.
    pending_shift: f32,
    /// How many rows the last [`show_wrapped_rows`] built (tests: it stays O(rows in view)).
    pub(crate) built_last_frame: usize,
}

impl RowHeights {
    /// Brings the cache to the list as it is: `len` rows wrapping at `width`, row `i`'s
    /// content keyed by `key_of(i)`. The keys are read only when `generation` (anything that
    /// changes when the rows or their content may have: a data generation, a filter, the open
    /// folds) or the length changes; at a new width every row is measured again.
    pub(crate) fn sync(
        &mut self,
        generation: u64,
        len: usize,
        width: f32,
        key_of: impl FnMut(usize) -> u64,
    ) {
        let new_width = self.width.to_bits() != width.to_bits();
        if !new_width && self.generation == Some(generation) && self.keys.len() == len {
            return;
        }
        let known: std::collections::HashMap<u64, f32> = if new_width {
            std::collections::HashMap::new()
        } else {
            self.keys
                .iter()
                .zip(&self.heights)
                .filter_map(|(k, h)| h.map(|h| (*k, h)))
                .collect()
        };
        self.width = width;
        self.generation = Some(generation);
        self.keys = (0..len).map(key_of).collect();
        self.heights = self.keys.iter().map(|k| known.get(k).copied()).collect();
        self.measured_n = self.heights.iter().flatten().count();
        self.measured_sum = self.heights.iter().flatten().sum();
    }

    fn len(&self) -> usize {
        self.heights.len()
    }

    fn set(&mut self, i: usize, h: f32) {
        if let Some(old) = self.heights[i] {
            self.measured_sum -= old;
        } else {
            self.measured_n += 1;
        }
        self.measured_sum += h;
        self.heights[i] = Some(h);
    }

    /// What a row not yet measured counts as: the mean of those measured, else `estimate`.
    fn estimate(&self, estimate: f32) -> f32 {
        if self.measured_n > 0 {
            self.measured_sum / self.measured_n as f32
        } else {
            estimate
        }
    }

    fn height(&self, i: usize, estimate: f32) -> f32 {
        self.heights
            .get(i)
            .copied()
            .flatten()
            .unwrap_or_else(|| self.estimate(estimate))
            .max(0.0)
    }

    /// Row `i`'s top in the content.
    fn top_of(&self, i: usize, estimate: f32, gap: f32) -> f32 {
        (0..i.min(self.heights.len()))
            .map(|j| self.height(j, estimate) + gap)
            .sum()
    }

    /// How many rows have a measured height (tests).
    #[cfg(test)]
    pub(crate) fn measured(&self) -> usize {
        self.measured_n
    }

    /// The rows' keys (tests).
    #[cfg(test)]
    pub(crate) fn keys(&self) -> &[u64] {
        &self.keys
    }

    /// Row `i`'s measured height, if it has one (tests).
    #[cfg(test)]
    pub(crate) fn measured_height(&self, i: usize) -> Option<f32> {
        self.heights.get(i).copied().flatten()
    }

    /// The list's height, `gap` between rows, unmeasured rows at their estimate.
    pub(crate) fn total(&self, estimate: f32, gap: f32) -> f32 {
        let n = self.heights.len();
        let unmeasured = n - self.measured_n;
        let sum = self.measured_sum + unmeasured as f32 * self.estimate(estimate).max(0.0);
        (sum + gap * n.saturating_sub(1) as f32).max(0.0)
    }
}

/// The most rows [`show_wrapped_rows`] measures ahead of the view in one frame.
const MEASURE_AHEAD_MAX: usize = 64;

/// A vertical scroll list of the rows `rows` was last [`RowHeights::sync`]ed to, of
/// differing heights, that builds only the rows in view: `add_row(ui, i)` draws row `i` and
/// returns the height it allocated, which `rows` keeps; `measure(ui, i)` returns that height
/// without drawing. Rows are `gap` apart. Ids stay stable as the view scrolls
/// (`skip_ahead_auto_ids`), as in `ScrollArea::show_rows`.
///
/// The row at the top of the view keeps its place on screen: before a frame is laid out,
/// the rows within about a view's height above it and two below are measured (at most
/// [`MEASURE_AHEAD_MAX`]), and when that, a change in the estimate for rows not yet measured,
/// or a change to the list moves the top row in the content, the scroll offset moves with
/// it. So a scroll only meets rows already measured; only a jump far away (a dragged thumb)
/// can show a row before it was measured, for that one frame.
pub(crate) fn show_wrapped_rows(
    ui: &mut egui::Ui,
    area: egui::ScrollArea,
    rows: &mut RowHeights,
    estimate: f32,
    gap: f32,
    mut measure: impl FnMut(&mut egui::Ui, usize) -> f32,
    mut add_row: impl FnMut(&mut egui::Ui, usize) -> f32,
) -> egui::scroll_area::ScrollAreaOutput<()> {
    let len = rows.len();
    rows.built_last_frame = 0;
    let anchor = rows
        .anchor
        .and_then(|(key, top)| rows.keys.iter().position(|k| *k == key).map(|a| (a, top)));
    if let Some((a, top)) = anchor {
        // Measure the rows the next scroll can reach, then keep the top row in place.
        let view_h = rows.view_h.max(estimate);
        let mut budget = MEASURE_AHEAD_MAX;
        let mut above = 0.0;
        for i in (0..a).rev() {
            if above >= view_h || budget == 0 {
                break;
            }
            if rows.heights[i].is_none() {
                let h = measure(ui, i);
                rows.set(i, h);
                budget -= 1;
            }
            above += rows.height(i, estimate) + gap;
        }
        let mut below = 0.0;
        for i in a..len {
            if below >= 2.0 * view_h || budget == 0 {
                break;
            }
            if rows.heights[i].is_none() {
                let h = measure(ui, i);
                rows.set(i, h);
                budget -= 1;
            }
            below += rows.height(i, estimate) + gap;
        }
        let moved = rows.top_of(a, estimate, gap) - top;
        if moved.abs() > 0.5 {
            rows.pending_shift += moved;
        }
    }
    let area = if rows.pending_shift.abs() > 0.5 {
        let offset = (rows.last_offset + rows.pending_shift).max(0.0);
        rows.pending_shift = 0.0;
        area.vertical_scroll_offset(offset)
    } else {
        area
    };
    let total = rows.total(estimate, gap);
    let mut first_drawn = None;
    let output = area.show_viewport(ui, |ui, viewport| {
        ui.set_height(total);
        let (first, top) =
            first_row_in_view(|i| rows.height(i, estimate), len, gap, viewport.min.y);
        let rect = egui::Rect::from_x_y_ranges(
            ui.max_rect().x_range(),
            (ui.max_rect().top() + top)..=(ui.max_rect().top() + total.max(top)),
        );
        let mut changed = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.spacing_mut().item_spacing.y = gap;
            ui.skip_ahead_auto_ids(first);
            let mut y = top;
            for i in first..len {
                if y > viewport.max.y {
                    break;
                }
                let h = add_row(ui, i);
                first_drawn.get_or_insert(i);
                rows.built_last_frame += 1;
                changed |= (rows.height(i, estimate) - h).abs() > 0.5;
                rows.set(i, h);
                y += h + gap;
            }
        });
        if changed {
            ui.ctx().request_repaint();
        }
    });
    // This frame's top row is the next frame's anchor.
    rows.anchor = first_drawn.map(|i| (rows.keys[i], rows.top_of(i, estimate, gap)));
    rows.last_offset = output.state.offset.y;
    rows.view_h = output.inner_rect.height();
    output
}

/// The first row whose bottom is at or below `y`, and that row's top; past the end (a list
/// that shrank while scrolled), the last row, so the view is never blank.
fn first_row_in_view(height: impl Fn(usize) -> f32, len: usize, gap: f32, y: f32) -> (usize, f32) {
    let mut top = 0.0;
    for i in 0..len {
        let h = height(i).max(0.0);
        if top + h >= y || i + 1 == len {
            return (i, top);
        }
        top += h + gap;
    }
    (0, 0.0)
}

#[cfg(test)]
mod tests {
    use super::{clean_line, clean_text, MAX_DETAIL_CHARS};

    #[test]
    fn clean_text_and_clean_line_strip_unsafe_display_chars() {
        let dirty = "ok\u{034F}cgj\u{E0041}tag\u{200B}zwsp\u{202E}rlo\x1b[31m•é";
        assert_eq!(clean_text(dirty), "okcgjtagzwsprlo[31m•é");
        assert_eq!(clean_line(dirty), "okcgjtagzwsprlo[31m•é");
    }

    #[test]
    fn clean_line_drops_cr_and_flattens_newline_and_tab_to_space() {
        let input = "a\r\nb\tc\rd";
        assert_eq!(clean_text(input), "a\nb\tcd");
        assert_eq!(clean_line(input), "a b cd");
    }

    #[test]
    fn clean_text_and_clean_line_truncate_at_max_detail_chars() {
        let exact = "x".repeat(MAX_DETAIL_CHARS);
        assert_eq!(clean_text(&exact), exact);
        assert_eq!(clean_line(&exact), exact);

        // Trailing unsafe chars after the limit do not trigger truncation.
        let exact_plus_unsafe = format!("{exact}\r\u{034F}\u{200B}\u{202E}\u{E0041}");
        assert_eq!(clean_text(&exact_plus_unsafe), exact);
        assert_eq!(clean_line(&exact_plus_unsafe), exact);

        // One extra safe char triggers ellipsis after MAX_DETAIL_CHARS chars.
        let over = format!("{exact}y");
        let expected_over = format!("{exact}…");
        assert_eq!(clean_text(&over), expected_over);
        assert_eq!(clean_line(&over), expected_over);

        // Single-pass clean_line drops `\r`, flattens `\n`/`\t` to `' '`, and counts toward limit.
        let prefix = "a".repeat(MAX_DETAIL_CHARS - 2);
        let line_over = format!("{prefix}\r\n\tb");
        assert_eq!(clean_line(&line_over), format!("{prefix}  …"));
    }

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

    /// The text of each laid-out line, trailing spaces dropped: the galley's text cut at each
    /// row's char count (a glyph per char; a glyph's own `chr` does not spell out a shaped
    /// cluster such as a ZWJ family).
    fn lines(galley: &egui::Galley) -> Vec<String> {
        let mut chars = galley.text().chars();
        galley
            .rows
            .iter()
            .map(|row| {
                let line: String = chars
                    .by_ref()
                    .take(row.char_count_including_newline().0)
                    .collect();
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

    /// Whether `line` starts with a char that belongs to the cluster before it: a combining
    /// mark, an emoji modifier, a variation selector or a joiner.
    fn starts_inside_a_cluster(line: &str) -> bool {
        line.chars().next().is_some_and(|c| {
            matches!(c, '\u{0300}'..='\u{036F}' | '\u{1F3FB}'..='\u{1F3FF}' | '\u{FE0F}' | '\u{200D}')
        })
    }

    #[test]
    fn an_over_long_token_breaks_between_clusters_never_inside_one() {
        let ctx = ctx();
        // One token far wider than the line, made of clusters: e + combining acute, a
        // thumbs-up with a skin tone, a family joined by ZWJs.
        let token: String = "e\u{301}👍🏽x👨\u{200D}👩\u{200D}👧".repeat(12);
        // After a space, and right after a word with nothing to break at between them.
        for (prefix, face) in [
            ("path ", Face::Sans),
            ("path ", Face::Mono),
            ("path", Face::Sans),
            ("path", Face::Mono),
        ] {
            for width in (30..=130).map(|w| w as f32) {
                let g = frame(&ctx, |ui| {
                    WrapText::new()
                        .sans(prefix, 12.0, TEXT)
                        .span(token.clone(), face, 12.0, TEXT)
                        .galley(ui, width)
                });
                let got = lines(&g);
                assert!(got.len() > 2, "{face:?} {width}: {got:?}");
                let all: String = got.concat().split_whitespace().collect();
                let want: String = format!("{prefix}{token}").split_whitespace().collect();
                assert_eq!(all, want, "{face:?} {width}: nothing lost");
                for line in &got {
                    assert!(
                        !starts_inside_a_cluster(line),
                        "{face:?} {width}: a line starts inside a cluster: {got:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_word_that_fits_without_its_space_is_not_split() {
        let ctx = ctx();
        let (g, w) = frame(&ctx, |ui| {
            let font = egui::FontId::proportional(12.0);
            let w = ui
                .painter()
                .layout_no_wrap("abcdefgh".to_string(), font, TEXT)
                .size()
                .x;
            // Room for the word, not for the word and its space.
            (
                WrapText::new()
                    .sans("abcdefgh abcdefgh", 12.0, TEXT)
                    .galley(ui, w + 1.0),
                w,
            )
        });
        assert!(!g.text().contains('\n'), "{:?} split at {w}", g.text());
        // Each word whole (at this exact width egui may set the space on a line of its own).
        let words: Vec<String> = lines(&g).into_iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(words, ["abcdefgh", "abcdefgh"]);
    }

    #[test]
    fn a_structural_cut_keeps_clusters_whole() {
        let ctx = ctx();
        let text: String = "ae\u{301}e\u{301}e\u{301}👍🏽👍🏽👍🏽 tail".repeat(4);
        let font = egui::FontId::proportional(12.0);
        let mut cuts = 0;
        for width in [20.0, 26.0, 33.0, 41.0, 50.0, 64.0, 77.0, 90.0] {
            let cut = frame(&ctx, |ui| elide_line(ui.painter(), &text, &font, width));
            if cut.is_empty() || cut == text {
                continue;
            }
            cuts += 1;
            let kept = cut.trim_end_matches('…');
            assert!(text.starts_with(kept), "{width}: {cut:?}");
            // The next char of the text, after what was kept, starts a cluster.
            let next = text[kept.len()..].chars().next();
            assert!(
                !next.is_some_and(|c| starts_inside_a_cluster(&c.to_string())),
                "{width}: the cut split a cluster: {cut:?}"
            );
        }
        assert!(cuts >= 4, "only {cuts} widths cut the line");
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
    fn keycaps_stay_with_the_wall_fonts_and_are_spelled_out_without_them() {
        use super::super::keycaps_for;
        assert_eq!(keycaps_for("⌘⇧K ⌥⌃X", false), "⌘⇧K ⌥⌃X");
        assert_eq!(keycaps_for("⌘⇧K ⌥⌃X", true), "⌘Shift+K Opt+Ctrl+X");
    }

    #[test]
    fn a_bold_span_is_set_in_the_bold_family_and_in_sans_without_it() {
        let family = |ctx: &egui::Context| {
            frame(ctx, |ui| {
                let g = WrapText::new().bold("Title", 13.0, TEXT).galley(ui, 200.0);
                g.job.sections[0].format.font_id.family.clone()
            })
        };
        assert_eq!(family(&ctx()), crate::ui::bold_family());
        // A context without the wall's fonts (no bold family): the sans, not a panic.
        let plain = egui::Context::default();
        assert_eq!(family(&plain), egui::FontFamily::Proportional);
        // And the bold face is a different face from the regular: its glyphs are wider.
        let ctx = ctx();
        let (bold_w, sans_w) = frame(&ctx, |ui| {
            (
                WrapText::new()
                    .bold("Fleet tasks", 13.0, TEXT)
                    .galley(ui, 400.0)
                    .size()
                    .x,
                WrapText::new()
                    .sans("Fleet tasks", 13.0, TEXT)
                    .galley(ui, 400.0)
                    .size()
                    .x,
            )
        });
        assert!(bold_w > sans_w + 1.0, "bold {bold_w} vs regular {sans_w}");
    }

    #[test]
    fn elide_galley_says_when_it_cut_and_keeps_the_keycaps() {
        let ctx = ctx();
        let font = egui::FontId::proportional(12.0);
        let (short, long) = frame(&ctx, |ui| {
            let p = ui.painter();
            (
                elide_galley(p, "⌘K find", font.clone(), TEXT, 200.0),
                elide_galley(
                    p,
                    "⌘K find a terminal, an agent or a verb by name",
                    font.clone(),
                    TEXT,
                    90.0,
                ),
            )
        });
        assert!(
            !short.1 && short.0.text() == "⌘K find",
            "{:?}",
            short.0.text()
        );
        assert!(long.1, "cut at 90 px");
        assert!(long.0.size().x <= 90.5, "{}", long.0.size().x);
        assert!(
            lines(&long.0)[0].starts_with('⌘'),
            "the keycap stays a keycap"
        );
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
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
            crate::ui::bold_family(),
        ] {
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
        // Emoji and CJK wrap, lose nothing, and no line starts inside a cluster.
        let mixed = "状态 ok 🙂 读取 done 東京 タスク 完了 👍🏽 next";
        let g = frame(&ctx, |ui| {
            WrapText::new().sans(mixed, 12.0, TEXT).galley(ui, 60.0)
        });
        let got = lines(&g);
        assert!(got.len() > 1, "{got:?}");
        let squeeze = |t: &str| t.split_whitespace().collect::<String>();
        assert_eq!(squeeze(&got.join(" ")), squeeze(mixed), "{got:?}");
        assert!(got.iter().all(|l| !starts_inside_a_cluster(l)), "{got:?}");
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
        assert_eq!(lines(&g).join(" ").replace(PILL_PAD, ""), t.text());
        // A line never breaks at a pill's padding (a sliver of fill alone at a line's end):
        // across widths that put a break near the pill, its text keeps both pads beside it.
        // (From 60 px: narrower, the pill alone is wider than a line and must break.)
        for width in (60..160).step_by(3) {
            let g = frame(&ctx, |ui| {
                WrapText::new()
                    .sans("one two three ", 12.0, TEXT)
                    .pill("review", 10.0, TEXT, egui::Color32::DARK_BLUE)
                    .sans("ready", 12.0, TEXT)
                    .galley(ui, width as f32)
            });
            let mut chars = g.text().chars();
            for row in &g.rows {
                let raw: String = chars
                    .by_ref()
                    .take(row.char_count_including_newline().0)
                    .collect();
                if raw.contains("review") {
                    let whole = format!("{PILL_PAD}review{PILL_PAD}");
                    assert!(
                        raw.contains(&whole),
                        "{width}: {raw:?} splits the pill from its pad"
                    );
                }
            }
        }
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

    /// One frame of a 400-row list in a 300 px scroll area: rows 40 px tall but for rows
    /// 100..=110, 200 px; `offset` scrolls it there. Returns each drawn row's screen top and
    /// the offset after.
    fn list_frame(
        ctx: &egui::Context,
        rows: &mut RowHeights,
        offset: Option<f32>,
    ) -> (std::collections::BTreeMap<usize, f32>, f32) {
        let height = |i: usize| {
            if (100..=110).contains(&i) {
                200.0
            } else {
                40.0
            }
        };
        frame(ctx, |ui| {
            let mut area = egui::ScrollArea::vertical()
                .id_salt("anchor_test")
                .max_height(300.0)
                .auto_shrink([false, false]);
            if let Some(o) = offset {
                area = area.vertical_scroll_offset(o);
            }
            let mut tops = std::collections::BTreeMap::new();
            rows.sync(0, 400, 300.0, |i| i as u64);
            let out = show_wrapped_rows(
                ui,
                area,
                rows,
                40.0,
                4.0,
                |_, i| height(i),
                |ui, i| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(300.0, height(i)), egui::Sense::hover());
                    tops.insert(i, rect.top());
                    height(i)
                },
            );
            (tops, out.state.offset.y)
        })
    }

    #[test]
    fn the_row_at_the_top_keeps_its_place_as_rows_above_get_measured() {
        let ctx = ctx();
        let mut rows = RowHeights::default();
        let _ = list_frame(&ctx, &mut rows, None);
        // Jump (a dragged thumb) to row 111: the tall rows just above were never in view.
        let (tops, _) = list_frame(&ctx, &mut rows, Some(111.0 * 44.0));
        let (row, y0) = (111, tops[&111]);
        assert!(rows.heights[109].is_none() && rows.heights[110].is_none());
        // The next frames measure rows 109 and 110 (200 px each, not the estimate), which
        // moves row 111 down 320 px in the content; on screen it stays put.
        let mut seen = list_frame(&ctx, &mut rows, None);
        for _ in 0..3 {
            seen = list_frame(&ctx, &mut rows, None);
        }
        let (tops, offset) = seen;
        assert_eq!(
            rows.heights[109],
            Some(200.0),
            "row 109 measured ahead of the view"
        );
        let now = tops.get(&row).copied();
        assert!(
            now.is_some_and(|y| (y - y0).abs() <= 1.0),
            "row {row} moved from {y0} to {now:?} as rows above it grew"
        );
        // Scroll up 100 px into the tall rows: everything moves by the scroll alone.
        let r = 113;
        let y = tops[&r];
        let _ = list_frame(&ctx, &mut rows, Some(offset - 100.0));
        let mut tops = list_frame(&ctx, &mut rows, None).0;
        for _ in 0..3 {
            tops = list_frame(&ctx, &mut rows, None).0;
        }
        let after = tops.get(&r).copied();
        assert_eq!(
            after.map(|a| (a - (y + 100.0)).abs() <= 1.0),
            Some(true),
            "row {r} was at {y}: 100 px lower is {}, it is at {after:?}",
            y + 100.0
        );
    }

    #[test]
    fn rows_in_view_follow_their_heights() {
        let heights = [30.0, 60.0, 30.0, 90.0];
        let h = |i: usize| heights[i];
        assert_eq!(first_row_in_view(h, 4, 4.0, 0.0), (0, 0.0));
        assert_eq!(first_row_in_view(h, 4, 4.0, 40.0), (1, 34.0));
        assert_eq!(first_row_in_view(h, 4, 4.0, 93.0), (1, 34.0));
        assert_eq!(first_row_in_view(h, 4, 4.0, 99.0), (2, 98.0));
        // Past the end (the list shrank while scrolled): the last row, not nothing.
        assert_eq!(first_row_in_view(h, 4, 4.0, 1000.0), (3, 132.0));
        assert_eq!(first_row_in_view(h, 0, 4.0, 50.0), (0, 0.0));
        let mut rows = RowHeights::default();
        rows.sync(0, 4, 100.0, |i| i as u64);
        assert_eq!(rows.total(28.0, 4.0), 4.0 * 28.0 + 12.0);
        // Unmeasured rows count as the mean of the measured ones.
        rows.set(1, 60.0);
        rows.set(2, 20.0);
        assert_eq!(rows.total(28.0, 4.0), 60.0 + 20.0 + 2.0 * 40.0 + 12.0);
        assert_eq!(rows.top_of(3, 28.0, 4.0), 40.0 + 60.0 + 20.0 + 12.0);
        // A new width measures every row again.
        rows.sync(0, 4, 120.0, |i| i as u64);
        assert_eq!(rows.heights, vec![None; 4]);
        // A new generation keeps the rows whose content is unchanged, wherever they moved.
        rows.set(1, 60.0);
        rows.set(2, 20.0);
        rows.sync(1, 5, 120.0, |i| [9, 2, 1, 7, 3][i]);
        assert_eq!(rows.heights, vec![None, Some(20.0), Some(60.0), None, None]);
        assert_eq!(rows.measured(), 2);
    }
}
