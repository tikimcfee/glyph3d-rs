//! Native zero-`egui` Command Palette surface: Stage's "Omnibus" card.
//!
//! Renders the palette over a full-viewport soft scrim:
//! - A top-anchored (~14.5% from top) centered card with a soft drop shadow, as tall as what it
//!   lists (`card_height` at most, clamped to viewport margins; compact in `rename_mode`).
//! - A tall query row: an accent `›` prompt, the query or a placeholder that teaches the
//!   prefixes (the caret before it), and a right-aligned `filtered / total` count.
//! - A row of scope chips (`"palette:scope:<id>"`) when the model carries scopes.
//! - A hardware-clipped [`UiClipRegion`] list: uppercase section headers, then rows with a
//!   leading glyph column, the label, and one outlined keycap per key of the shortcut; true
//!   sub-pixel scrolling, clipped `"palette:<idx>"` hit boxes, and a slim rounded scrollbar.
//! - A keycap footer (`↑↓ move`, `↵ run`, `⇥ scope`, `esc close`), or a hint line.
//! - Shared [`palette_list_metrics`] geometry helper so [`ScrollState`](crate::scroll::ScrollState)
//!   and [`build_palette`] always agree on viewport bounds, content height, and item spans.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_color, clip_to_bounds, join_prefix_str, join_prefix_u64, safe_border, safe_radius,
    text_y_centered, UiClipRegion, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Default Command Palette card width in logical pixels.
pub const PALETTE_DEFAULT_WIDTH: f32 = 580.0;
/// Default Command Palette card height in logical pixels.
pub const PALETTE_DEFAULT_HEIGHT: f32 = 520.0;
/// Minimum configurable Command Palette card width in logical pixels.
pub const PALETTE_MIN_WIDTH: f32 = 320.0;
/// Maximum configurable Command Palette card width in logical pixels.
pub const PALETTE_MAX_WIDTH: f32 = 960.0;
/// Minimum configurable Command Palette card height in logical pixels.
pub const PALETTE_MIN_HEIGHT: f32 = 240.0;
/// Maximum configurable Command Palette card height in logical pixels.
pub const PALETTE_MAX_HEIGHT: f32 = 900.0;
/// Hit-box id prefix of a scope chip: `"palette:scope:<id>"`.
pub const PALETTE_SCOPE_HIT_PREFIX: &str = "palette:scope:";

fn default_card_width() -> f32 {
    PALETTE_DEFAULT_WIDTH
}

fn default_card_height() -> f32 {
    PALETTE_DEFAULT_HEIGHT
}

/// One row inside the Command Palette scrollable list: either a non-selectable section header or
/// an executable command item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaletteEntry {
    /// Non-selectable uppercase section header (e.g. `"Recent"`, `"Fleet & Terminals"`).
    Header(String),
    /// Selectable, executable palette item.
    Item {
        /// Stable executable row index emitted in hit box `"palette:<index>"` and matched
        /// against [`PaletteModel::selected`] and [`PaletteModel::hovered`].
        index: usize,
        /// Primary command label.
        label: String,
        /// Category name, drawn as a quiet right-side pill when `show_category_tags` is set and
        /// the palette has no scope row.
        #[serde(default)]
        category: String,
        /// Optional shortcut (e.g. `"Super+T"`, `"Shift+Super+D"`), drawn one keycap per key.
        #[serde(default)]
        shortcut: String,
        /// Optional leading icon glyph (e.g. `"›"`, `"◆"`, `"▦"`), drawn in a column of its own.
        #[serde(default)]
        glyph: String,
    },
}

/// One chip of the palette's scope row. A click (`"palette:scope:<id>"`) narrows the list to
/// that scope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaletteScopeChip {
    /// Stable id in the chip's hit box, [`PALETTE_SCOPE_HIT_PREFIX`]`<id>`.
    pub id: String,
    /// The query prefix that also selects this scope (`@`, `#`, `/`, `>`), drawn dim before the
    /// label; empty for none.
    pub prefix: String,
    pub label: String,
    /// The scope the list shows.
    pub active: bool,
}

/// Complete view model for the grouped, pixel-scrolled Command Palette HUD overlay.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaletteModel {
    pub query: String,
    /// Optional character-index caret inside `query` (`None` places the caret at end of text).
    pub query_cursor: Option<usize>,
    /// Quiet placeholder shown when `query` is empty (defaults cleanly when empty).
    pub placeholder: String,
    /// Ordered entries (section headers + executable items) rendered inside the scroll clip region.
    pub entries: Vec<PaletteEntry>,
    /// Currently keyboard-selected item index (matches `PaletteEntry::Item::index`).
    pub selected: usize,
    /// Currently hovered item index (matches `PaletteEntry::Item::index`), if any.
    pub hovered: Option<usize>,
    /// Vertical pixel scroll offset inside the list viewport (`0.0..=max_scroll_px`).
    pub scroll_px: f32,
    /// Number of matching executable items (displayed in the query row count badge).
    pub filtered_count: usize,
    /// Total number of executable items before filtering (`"filtered / total"`).
    pub total_count: usize,
    /// When true (during search) and there is no scope row, draw quiet category pills beside
    /// items.
    pub show_category_tags: bool,
    /// Optional footer hint. Empty draws the keycap footer (`↑↓ move`, `↵ run`, `⇥ scope`,
    /// `esc close`), or the rename prompt's hint in `rename_mode`.
    pub footer_hint: String,
    /// Compact layout for inline window/session rename mode.
    pub rename_mode: bool,
    /// Desired card width in logical px (`0.0` defaults to [`PALETTE_DEFAULT_WIDTH`]).
    #[serde(default = "default_card_width")]
    pub card_width: f32,
    /// Desired card height in logical px (`0.0` defaults to [`PALETTE_DEFAULT_HEIGHT`]).
    #[serde(default = "default_card_height")]
    pub card_height: f32,
    /// The scope row under the query, in order (none in `rename_mode` or when empty).
    pub scopes: Vec<PaletteScopeChip>,
}

impl Default for PaletteModel {
    fn default() -> Self {
        Self {
            query: String::new(),
            query_cursor: None,
            placeholder: String::new(),
            entries: Vec::new(),
            selected: 0,
            hovered: None,
            scroll_px: 0.0,
            filtered_count: 0,
            total_count: 0,
            show_category_tags: false,
            footer_hint: String::new(),
            rename_mode: false,
            card_width: PALETTE_DEFAULT_WIDTH,
            card_height: PALETTE_DEFAULT_HEIGHT,
            scopes: Vec::new(),
        }
    }
}

impl PaletteModel {
    fn shows_scopes(&self) -> bool {
        !self.rename_mode && !self.scopes.is_empty()
    }
}

/// The keys of a `+`-joined shortcut, one keycap each: `"Shift+Super+D"` is `Shift`, `Super`,
/// `D`, and a `+` right after a separator is the key itself (`"Super++"` is `Super`, `+`).
#[must_use]
pub fn shortcut_keys(shortcut: &str) -> Vec<&str> {
    let s = shortcut.trim();
    let mut keys = Vec::new();
    let mut start = 0;
    for (i, ch) in s.char_indices() {
        // A `+` separates only what is before it from what follows; one with nothing before it
        // since the last separator is a key.
        if ch == '+' && i > start {
            keys.push(s[start..i].trim());
            start = i + 1;
        }
    }
    if start < s.len() {
        keys.push(s[start..].trim());
    }
    keys.retain(|k| !k.is_empty());
    keys
}

/// Shared layout geometry for [`build_palette`] and [`ScrollState`](crate::scroll::ScrollState).
///
/// Computing these numbers from one pure helper guarantees pixel-scroll clamping, scrollbar
/// thumbs, hit-box clipping, and keyboard `ensure_visible` never drift apart.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PaletteListMetrics {
    /// Centered, top-anchored card `[x, y, width, height]` in viewport-local logical px.
    pub card_rect: [f32; 4],
    /// Scrollable clip viewport `[x, y, width, height]` inside `card_rect`.
    pub viewport_rect: [f32; 4],
    /// Total vertical content height of all entries + padding in logical px.
    pub content_height: f32,
    /// Maximum vertical scroll offset `(content_height - viewport_rect[3]).max(0.0)`.
    pub max_scroll_px: f32,
    item_spans: Vec<(usize, f32, f32)>,
}

impl PaletteListMetrics {
    /// Content-local `(y0, y1)` vertical span for the item whose `PaletteEntry::Item::index`
    /// equals `item_idx`, or `None` if not present.
    #[must_use]
    pub fn item_y_span(&self, item_idx: usize) -> Option<(f32, f32)> {
        self.item_spans
            .iter()
            .find(|(idx, _, _)| *idx == item_idx)
            .map(|&(_, y0, y1)| (y0, y1))
    }
}

/// How far the placeholder starts after the query's left edge: the caret and a gap.
const PLACEHOLDER_INSET: f32 = 6.0;
const ROW_GAP: f32 = 2.0;
const HEADER_TOP_GAP: f32 = 8.0;
/// The list's padding inside the card, both ways.
const LIST_PAD_Y: f32 = 6.0;
const LIST_PAD_X: f32 = 6.0;
/// A row's content inset from its highlight.
const ROW_PAD_X: f32 = 10.0;
/// Between the glyph column and the label (and the prompt and the query).
const GLYPH_GAP: f32 = 9.0;
const CHIPS_PAD_X: f32 = 10.0;
const CHIPS_PAD_Y: f32 = 7.0;
const CHIP_GAP: f32 = 4.0;
const CHIP_PAD_X: f32 = 8.0;
const CHIP_PREFIX_GAP: f32 = 5.0;
const KEYCAP_PAD_X: f32 = 5.0;
const KEYCAP_GAP: f32 = 3.0;
const FOOTER_PAD_X: f32 = 12.0;
const FOOTER_GROUP_GAP: f32 = 14.0;
/// Between a footer keycap and the word after it.
const FOOTER_KEY_GAP: f32 = 5.0;
const SHADOW_OFFSET_Y: f32 = 6.0;
const SHADOW_BLUR: f32 = 24.0;
const SHADOW_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.44];
const SHADOW_Z: f32 = 0.04;
const SCROLLBAR_GUTTER: f32 = crate::scroll::SCROLLBAR_GUTTER_PX;

#[derive(Clone, Copy)]
struct PaletteTypography {
    font_px: f32,
    query_px: f32,
    tiny_px: f32,
    query_h: f32,
    chip_h: f32,
    chips_h: f32,
    keycap_h: f32,
    header_row_h: f32,
    item_row_h: f32,
    footer_h: f32,
    glyph_w: f32,
}

impl PaletteTypography {
    /// Sizes at `theme`'s font size; `compact` is the rename prompt's shorter query row.
    fn new(theme: &ThemeTokens, compact: bool) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(10.0, 18.0);
        let query_px = (font_px + 1.0).clamp(11.0, 20.0);
        let tiny_px = (font_px - 2.5).clamp(8.5, 14.0);
        let keycap_h = (tiny_px + 7.5).clamp(16.0, 22.0);
        let chip_h = (tiny_px + 11.5).clamp(20.0, 26.0);
        Self {
            font_px,
            query_px,
            tiny_px,
            query_h: if compact {
                (query_px + 18.0).clamp(30.0, 42.0)
            } else {
                (query_px + 30.0).clamp(40.0, 50.0)
            },
            chip_h,
            chips_h: chip_h + CHIPS_PAD_Y * 2.0,
            keycap_h,
            header_row_h: (tiny_px + 10.0).clamp(18.0, 24.0),
            item_row_h: (font_px + 17.0).clamp(28.0, 36.0),
            footer_h: keycap_h + 10.0,
            glyph_w: (font_px + 7.0).clamp(18.0, 26.0),
        }
    }
}

#[derive(Clone, Copy)]
struct EntrySpan {
    entry_idx: usize,
    y0: f32,
    y1: f32,
}

fn layout_entries(entries: &[PaletteEntry], typo: PaletteTypography) -> (Vec<EntrySpan>, f32) {
    if entries.is_empty() {
        return (Vec::new(), 0.0);
    }
    let mut spans = Vec::with_capacity(entries.len());
    let mut y = LIST_PAD_Y;
    for (i, entry) in entries.iter().enumerate() {
        let row_h = match entry {
            PaletteEntry::Header(_) => {
                if i > 0 {
                    y += HEADER_TOP_GAP;
                }
                typo.header_row_h
            }
            PaletteEntry::Item { .. } => typo.item_row_h,
        };
        spans.push(EntrySpan {
            entry_idx: i,
            y0: y,
            y1: y + row_h,
        });
        y += row_h + ROW_GAP;
    }
    let content_height = (y - ROW_GAP + LIST_PAD_Y).max(0.0);
    (spans, content_height)
}

/// Where everything on the card goes. Top down inside its 1 px border: the query row, a
/// hairline, the scope row and a hairline, the list, a hairline, the footer. A card too short
/// for all of it drops the scope row, then the footer, before the list.
struct PaletteCardGeometry {
    card_rect: [f32; 4],
    query_rect: [f32; 4],
    chips_rect: Option<[f32; 4]>,
    viewport_rect: [f32; 4],
    footer_rect: Option<[f32; 4]>,
    content_height: f32,
    max_scroll_px: f32,
}

fn palette_card_geometry(
    model: &PaletteModel,
    w: f32,
    h: f32,
    content_height: f32,
    typo: PaletteTypography,
) -> PaletteCardGeometry {
    let margin_x = 16.0_f32.min(w * 0.05);
    let margin_y = 16.0_f32.min(h * 0.05);
    let avail_w = (w - margin_x * 2.0).max(0.0);
    let avail_h = (h - margin_y * 2.0).max(0.0);

    let req_w = if model.card_width.is_finite() && model.card_width > 0.0 {
        model.card_width.clamp(PALETTE_MIN_WIDTH, PALETTE_MAX_WIDTH)
    } else {
        PALETTE_DEFAULT_WIDTH
    };
    let req_h = if model.card_height.is_finite() && model.card_height > 0.0 {
        model
            .card_height
            .clamp(PALETTE_MIN_HEIGHT, PALETTE_MAX_HEIGHT)
    } else {
        PALETTE_DEFAULT_HEIGHT
    };

    let card_w = req_w.min(avail_w.max(w.min(180.0))).min(w);
    let chips_block = if model.shows_scopes() {
        typo.chips_h + 1.0
    } else {
        0.0
    };
    let chrome_h = 1.0 + typo.query_h + 1.0 + chips_block + 1.0 + typo.footer_h + 1.0;

    let max_card_h = avail_h.max(h.min(120.0)).min(h);
    // As tall as what it lists: its configured height at most, and unless it is the rename
    // prompt its minimum at least, so a search does not leave half a card empty.
    let min_body = typo.item_row_h + LIST_PAD_Y * 2.0;
    let wanted = chrome_h + content_height.max(min_body);
    let floor = if model.rename_mode {
        0.0
    } else {
        PALETTE_MIN_HEIGHT.min(req_h)
    };
    let card_h = wanted.max(floor).min(req_h).min(max_card_h);

    let card_x = ((w - card_w) * 0.5).floor().max(0.0);
    let max_y = (h - margin_y - card_h).max(0.0);
    let top_anchor = (h * 0.145).round();
    let card_y = top_anchor.clamp(margin_y.min(max_y), max_y);

    let inner_x = card_x + 1.0;
    let inner_w = (card_w - 2.0).max(0.0);
    let top = card_y + 1.0;
    let bottom = (card_y + card_h - 1.0).max(top);
    let query_h = typo.query_h.min(bottom - top);
    let query_rect = [inner_x, top, inner_w, query_h];
    let mut y = top + query_h + 1.0;
    let footer_need = 1.0 + typo.footer_h;
    let fits = |y: f32, need: f32| y + need <= bottom + 0.01;
    let chips_rect =
        (model.shows_scopes() && fits(y, typo.chips_h + 1.0 + footer_need)).then(|| {
            let r = [inner_x, y, inner_w, typo.chips_h];
            y += typo.chips_h + 1.0;
            r
        });
    let footer_rect =
        fits(y, footer_need).then_some([inner_x, bottom - typo.footer_h, inner_w, typo.footer_h]);
    let list_bottom = footer_rect.map_or(bottom, |f| f[1] - 1.0);
    let viewport_rect = [
        card_x + LIST_PAD_X.min(card_w * 0.5),
        y.min(list_bottom),
        (card_w - LIST_PAD_X * 2.0).max(0.0),
        (list_bottom - y).max(0.0),
    ];
    let max_scroll_px = (content_height - viewport_rect[3]).max(0.0);

    PaletteCardGeometry {
        card_rect: [card_x, card_y, card_w, card_h],
        query_rect,
        chips_rect,
        viewport_rect,
        footer_rect,
        content_height,
        max_scroll_px,
    }
}

/// Compute exact shared layout metrics for the Command Palette card and scrollable viewport.
#[must_use]
pub fn palette_list_metrics(
    model: &PaletteModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> PaletteListMetrics {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    if w <= 0.0 || h <= 0.0 {
        return PaletteListMetrics::default();
    }

    let typo = PaletteTypography::new(theme, model.rename_mode);
    let (spans, content_height) = layout_entries(&model.entries, typo);
    let item_spans = spans
        .iter()
        .filter_map(|s| match &model.entries[s.entry_idx] {
            PaletteEntry::Item { index, .. } => Some((*index, s.y0, s.y1)),
            PaletteEntry::Header(_) => None,
        })
        .collect();
    let geom = palette_card_geometry(model, w, h, content_height, typo);

    PaletteListMetrics {
        card_rect: geom.card_rect,
        viewport_rect: geom.viewport_rect,
        content_height: geom.content_height,
        max_scroll_px: geom.max_scroll_px,
        item_spans,
    }
}

/// Ideal Command Palette card height that displays `rows` executable rows cleanly at `theme`'s
/// sizes, under the query row and the scope row.
#[must_use]
pub fn palette_height_for_rows(rows: usize, theme: &ThemeTokens) -> f32 {
    let typo = PaletteTypography::new(theme, false);
    let rows_f = rows.max(1) as f32;
    let list_h = LIST_PAD_Y * 2.0 + rows_f * typo.item_row_h + (rows_f - 1.0) * ROW_GAP;
    1.0 + typo.query_h + 1.0 + typo.chips_h + 1.0 + list_h + 1.0 + typo.footer_h + 1.0
}

/// The x edges every row and the query row share: where content starts, where the label (and
/// the query) starts after the glyph column, and where right-aligned content ends.
#[derive(Clone, Copy)]
struct Columns {
    content_x: f32,
    glyph_w: f32,
    label_x: f32,
    content_right: f32,
}

impl Columns {
    fn new(card: [f32; 4], typo: PaletteTypography, has_glyphs: bool) -> Self {
        let content_x = card[0] + LIST_PAD_X + ROW_PAD_X;
        let glyph_w = if has_glyphs { typo.glyph_w } else { 0.0 };
        Self {
            content_x,
            glyph_w,
            label_x: content_x + if has_glyphs { glyph_w + GLYPH_GAP } else { 0.0 },
            content_right: card[0] + card[2] - LIST_PAD_X - ROW_PAD_X,
        }
    }
}

/// Build the full-viewport Command Palette overlay (`bg_scrim` backdrop + top-anchored card and
/// its shadow + query row + scope row + GPU-clipped pixel-scrolled entry list + slim scrollbar
/// + footer).
///
/// Deterministic hit boxes emitted:
/// - `"palette:backdrop"` (full viewport scrim, registered first)
/// - `"palette:card"` (modal card interior shield, registered second)
/// - `"palette:query"` (query input bar)
/// - `"palette:scope:<id>"` (one per scope chip shown)
/// - `"palette:scroll_area"` (scrollable list viewport)
/// - `"palette:<index>"` (per-item hit boxes strictly clipped to `viewport_rect`)
#[must_use]
pub fn build_palette(model: &PaletteModel, size: (f32, f32), theme: &ThemeTokens) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    if w <= 0.0 || h <= 0.0 {
        return UiDrawList::new(w, h);
    }

    let bounds = (w, h);
    let typo = PaletteTypography::new(theme, model.rename_mode);
    let (spans, content_height) = layout_entries(&model.entries, typo);
    let geom = palette_card_geometry(model, w, h, content_height, typo);
    let est_visible = ((geom.viewport_rect[3] / (typo.item_row_h + ROW_GAP)) as usize + 3)
        .min(model.entries.len());
    let mut dl = UiDrawList::with_capacity(
        w,
        h,
        12 + model.scopes.len(),
        8 + model.scopes.len() * 2,
        4 + est_visible + model.scopes.len(),
    );

    // 1. Full-viewport soft scrim (first hit box so outside clicks dismiss cleanly).
    if let Some(bg) = clip_to_bounds([0.0, 0.0, w, h], bounds) {
        dl.rects.push(UiRect {
            rect: bg,
            fill: clean_color(theme.bg_scrim.0),
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        dl.hit_boxes.push(UiHitBox {
            id: "palette:backdrop".to_owned(),
            rect: bg,
        });
    }

    // 2. The card, floating on a soft shadow (second hit box shields dead-space clicks).
    let Some(card) = clip_to_bounds(geom.card_rect, bounds) else {
        return dl;
    };
    let card_radius = safe_radius((theme.radius_md + 3.0).min(14.0), card);
    dl.push_shadow(
        [card[0], card[1] + SHADOW_OFFSET_Y, card[2], card[3]],
        SHADOW_COLOR,
        card_radius,
        SHADOW_BLUR,
        SHADOW_Z,
    );
    dl.rects.push(UiRect {
        rect: card,
        fill: clean_color(theme.bg_panel.with_alpha(1.0).0),
        border: clean_color(theme.border_subtle.0),
        border_width: safe_border(1.0, card),
        radius: card_radius,
        corners: 0,
        z: 0.10,
    });
    dl.hit_boxes.push(UiHitBox {
        id: "palette:card".to_owned(),
        rect: card,
    });

    if card[2] < 60.0 || card[3] < 48.0 {
        return dl;
    }

    let has_glyphs = !model.scopes.is_empty()
        || model
            .entries
            .iter()
            .any(|e| matches!(e, PaletteEntry::Item { glyph, .. } if !glyph.trim().is_empty()));
    let cols = Columns::new(card, typo, has_glyphs);

    // 3. Query row.
    if let Some(qrect) = clip_to_bounds(geom.query_rect, bounds) {
        render_query_row(&mut dl, model, qrect, cols, typo, theme, bounds);
        dl.hit_boxes.push(UiHitBox {
            id: "palette:query".to_owned(),
            rect: qrect,
        });
        push_divider(
            &mut dl,
            [qrect[0], qrect[1] + qrect[3], qrect[2], 1.0],
            theme,
            bounds,
        );
    }

    // 4. Scope row.
    if let Some(chips) = geom.chips_rect.and_then(|r| clip_to_bounds(r, bounds)) {
        render_scope_chips(&mut dl, model, chips, typo, theme, bounds);
        push_divider(
            &mut dl,
            [chips[0], chips[1] + chips[3], chips[2], 1.0],
            theme,
            bounds,
        );
    }

    // 5. Hardware-clipped scrollable viewport (`UiClipRegion`).
    if let Some(vp) = clip_to_bounds(geom.viewport_rect, bounds) {
        dl.hit_boxes.push(UiHitBox {
            id: "palette:scroll_area".to_owned(),
            rect: vp,
        });
        render_scroll_list(&mut dl, model, &geom, &spans, vp, cols, typo, theme, bounds);
    }

    // 6. Footer: keycaps, or a hint line.
    if let Some(frect) = geom.footer_rect.and_then(|r| clip_to_bounds(r, bounds)) {
        push_divider(
            &mut dl,
            [frect[0], frect[1] - 1.0, frect[2], 1.0],
            theme,
            bounds,
        );
        render_footer(&mut dl, model, frect, typo, theme);
    }

    dl
}

fn push_divider(dl: &mut UiDrawList, rect: [f32; 4], theme: &ThemeTokens, bounds: (f32, f32)) {
    if let Some(r) = clip_to_bounds(rect, bounds) {
        dl.rects.push(UiRect {
            rect: r,
            fill: clean_color(theme.border_subtle.with_alpha(0.32).0),
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.14,
        });
    }
}

/// An outlined keycap at `x` (as wide as its key needs, never narrower than it is tall),
/// vertically centred in `row`: its width.
#[expect(
    clippy::too_many_arguments,
    reason = "a keycap is drawn into either the card or a clip region, at a row's sizes"
)]
fn push_keycap(
    rects: &mut Vec<UiRect>,
    texts: &mut Vec<UiText>,
    key: &str,
    x: f32,
    row: [f32; 4],
    typo: PaletteTypography,
    color: Color,
    theme: &ThemeTokens,
) -> f32 {
    let w = keycap_width(key, typo, theme);
    let rect = [x, row[1] + (row[3] - typo.keycap_h) * 0.5, w, typo.keycap_h];
    rects.push(UiRect {
        rect,
        fill: [0.0; 4],
        border: clean_color(theme.border_subtle.0),
        border_width: safe_border(1.0, rect),
        radius: safe_radius(4.0, rect),
        corners: 0,
        z: 0.18,
    });
    let tw = theme.text_width(key, typo.tiny_px);
    texts.push(UiText {
        pos: [x + (w - tw) * 0.5, text_y_centered(rect, typo.tiny_px)],
        text: key.to_owned(),
        color: clean_color(color.0),
        font_px: typo.tiny_px,
        max_width: Some(tw.max(1.0)),
        z: 0.24,
    });
    w
}

fn keycap_width(key: &str, typo: PaletteTypography, theme: &ThemeTokens) -> f32 {
    (theme.text_width(key, typo.tiny_px) + KEYCAP_PAD_X * 2.0).max(typo.keycap_h)
}

/// How wide a shortcut's keycaps are, side by side.
fn keycaps_width(keys: &[&str], typo: PaletteTypography, theme: &ThemeTokens) -> f32 {
    keys.iter()
        .map(|k| keycap_width(k, typo, theme))
        .sum::<f32>()
        + KEYCAP_GAP * keys.len().saturating_sub(1) as f32
}

fn render_query_row(
    dl: &mut UiDrawList,
    model: &PaletteModel,
    qrect: [f32; 4],
    cols: Columns,
    typo: PaletteTypography,
    theme: &ThemeTokens,
    bounds: (f32, f32),
) {
    // The prompt stands in the glyph column, so the query starts where the labels do.
    let prompt = "›";
    let prompt_tw = theme.text_width(prompt, typo.query_px);
    let prompt_col = cols.glyph_w.max(prompt_tw);
    let text_x = cols.content_x + prompt_col + GLYPH_GAP;
    if cols.content_right - cols.content_x > prompt_col + GLYPH_GAP + 8.0 {
        dl.texts.push(UiText {
            pos: [
                cols.content_x + (prompt_col - prompt_tw) * 0.5,
                text_y_centered(qrect, typo.query_px),
            ],
            text: prompt.to_owned(),
            color: clean_color(theme.accent.0),
            font_px: typo.query_px,
            max_width: Some(prompt_tw.max(1.0)),
            z: 0.24,
        });
    }

    // Right-aligned match count (`"12 / 64"`), ending where the keycaps under it end.
    let mut right_x = cols.content_right;
    if !model.rename_mode && (model.total_count > 0 || model.filtered_count > 0) {
        let count_text = if model.total_count > 0 {
            format!("{} / {}", model.filtered_count, model.total_count)
        } else {
            model.filtered_count.to_string()
        };
        let count_w = theme.text_width(&count_text, typo.tiny_px);
        if right_x - count_w > text_x + 48.0 {
            let cx = right_x - count_w;
            dl.texts.push(UiText {
                pos: [cx, text_y_centered(qrect, typo.tiny_px)],
                text: count_text,
                color: clean_color(theme.text_muted.with_alpha(0.75).0),
                font_px: typo.tiny_px,
                max_width: Some(count_w.max(1.0)),
                z: 0.24,
            });
            right_x = cx - 8.0;
        }
    }

    let text_max_w = (right_x - text_x).max(0.0);
    let text_y = text_y_centered(qrect, typo.query_px);
    if text_max_w <= 4.0 {
        return;
    }
    if !model.query.is_empty() {
        dl.texts.push(UiText {
            pos: [text_x, text_y],
            text: model.query.clone(),
            color: clean_color(theme.text_primary.0),
            font_px: typo.query_px,
            max_width: Some(text_max_w),
            z: 0.24,
        });
    } else {
        let placeholder = if !model.placeholder.trim().is_empty() {
            model.placeholder.trim()
        } else if model.rename_mode {
            "New name..."
        } else {
            "Type a command..."
        };
        // After the caret, which stands where typing starts, not under it.
        let text_x = text_x + PLACEHOLDER_INSET;
        let text_max_w = (text_max_w - PLACEHOLDER_INSET).max(0.0);
        dl.texts.push(UiText {
            pos: [text_x, text_y],
            text: theme
                .fit(placeholder, text_max_w, typo.query_px)
                .into_owned(),
            color: clean_color(theme.text_muted.with_alpha(0.60).0),
            font_px: typo.query_px,
            max_width: Some(text_max_w),
            z: 0.24,
        });
    }

    // Focused caret measured in Unicode display columns via `approx_text_width` (zero alloc).
    let prefix_w = match model.query_cursor {
        Some(0) => 0.0,
        Some(caret_chars) => {
            let prefix = model
                .query
                .char_indices()
                .nth(caret_chars)
                .map_or(model.query.as_str(), |(byte_idx, _)| {
                    &model.query[..byte_idx]
                });
            theme.text_width(prefix, typo.query_px)
        }
        None => theme.text_width(&model.query, typo.query_px),
    };
    let caret_x = (text_x + prefix_w).min((right_x - 2.0).max(text_x));
    let caret_h = (typo.query_px + 4.0).min((qrect[3] - 8.0).max(8.0));
    let caret_y = qrect[1] + (qrect[3] - caret_h) * 0.5;
    if let Some(cr) = clip_to_bounds([caret_x, caret_y, 1.5, caret_h], bounds) {
        dl.rects.push(UiRect {
            rect: cr,
            fill: clean_color(theme.accent.0),
            border: [0.0; 4],
            border_width: 0.0,
            radius: safe_radius(0.75, cr),
            corners: 0,
            z: 0.28,
        });
    }
}

/// The scope row: one rounded chip per scope, its query prefix dim before its label, the active
/// one filled. Chips that do not fit are left out, tighter spacing tried first.
fn render_scope_chips(
    dl: &mut UiDrawList,
    model: &PaletteModel,
    rect: [f32; 4],
    typo: PaletteTypography,
    theme: &ThemeTokens,
    bounds: (f32, f32),
) {
    let px = typo.tiny_px;
    let prefix_w = |c: &PaletteScopeChip| {
        let p = c.prefix.trim();
        if p.is_empty() {
            0.0
        } else {
            theme.text_width(p, px) + CHIP_PREFIX_GAP
        }
    };
    let natural = |c: &PaletteScopeChip, pad: f32| {
        prefix_w(c) + theme.text_width(c.label.trim(), px) + pad * 2.0
    };
    let room = (rect[2] - CHIPS_PAD_X * 2.0).max(0.0);
    let total = |pad: f32, gap: f32| {
        model.scopes.iter().map(|c| natural(c, pad)).sum::<f32>()
            + gap * model.scopes.len().saturating_sub(1) as f32
    };
    let (pad, gap) = if total(CHIP_PAD_X, CHIP_GAP) <= room {
        (CHIP_PAD_X, CHIP_GAP)
    } else {
        (5.0, 2.0)
    };

    let right = rect[0] + rect[2] - CHIPS_PAD_X;
    let chip_y = rect[1] + (rect[3] - typo.chip_h) * 0.5;
    let mut x = rect[0] + CHIPS_PAD_X;
    for chip in &model.scopes {
        let cw = natural(chip, pad);
        if x + cw > right + 0.01 {
            break;
        }
        let crect = [x, chip_y, cw, typo.chip_h];
        if chip.active {
            dl.rects.push(UiRect {
                rect: crect,
                fill: clean_color(theme.bg_selected.0),
                border: [0.0; 4],
                border_width: 0.0,
                radius: safe_radius(theme.radius_sm, crect),
                corners: 0,
                z: 0.16,
            });
        }
        let ty = text_y_centered(crect, px);
        let mut tx = x + pad;
        let prefix = chip.prefix.trim();
        if !prefix.is_empty() {
            let pw = theme.text_width(prefix, px);
            dl.texts.push(UiText {
                pos: [tx, ty],
                text: prefix.to_owned(),
                color: clean_color(theme.text_muted.with_alpha(0.50).0),
                font_px: px,
                max_width: Some(pw.max(1.0)),
                z: 0.24,
            });
            tx += pw + CHIP_PREFIX_GAP;
        }
        let label = chip.label.trim();
        let lw = theme.text_width(label, px);
        dl.texts.push(UiText {
            pos: [tx, ty],
            text: label.to_owned(),
            color: clean_color(if chip.active {
                theme.text_primary.0
            } else {
                theme.text_muted.0
            }),
            font_px: px,
            max_width: Some(lw.max(1.0)),
            z: 0.24,
        });
        if let Some(hit) = clip_to_bounds(crect, bounds) {
            dl.hit_boxes.push(UiHitBox {
                id: join_prefix_str(PALETTE_SCOPE_HIT_PREFIX, chip.id.trim()),
                rect: hit,
            });
        }
        x += cw + gap;
    }
}

/// The footer: a hint line when the model gives one or in `rename_mode`, else keycaps for
/// moving, running, cycling scopes (when there are scopes) and, at the right, closing.
fn render_footer(
    dl: &mut UiDrawList,
    model: &PaletteModel,
    frect: [f32; 4],
    typo: PaletteTypography,
    theme: &ThemeTokens,
) {
    let left = frect[0] + FOOTER_PAD_X;
    let right = frect[0] + frect[2] - FOOTER_PAD_X;
    let word_color = theme.text_muted.with_alpha(0.78);
    let hint = model.footer_hint.trim();
    if !hint.is_empty() || model.rename_mode {
        let hint = if hint.is_empty() {
            "↵ rename  ·  Esc cancel"
        } else {
            hint
        };
        let hint_max = (right - left).max(0.0);
        if hint_max > 12.0 {
            dl.texts.push(UiText {
                pos: [left, text_y_centered(frect, typo.tiny_px)],
                text: theme.fit(hint, hint_max, typo.tiny_px).into_owned(),
                color: clean_color(word_color.0),
                font_px: typo.tiny_px,
                max_width: Some(hint_max),
                z: 0.22,
            });
        }
        return;
    }

    let group_w = |key: &str, word: &str| {
        keycap_width(key, typo, theme) + FOOTER_KEY_GAP + theme.text_width(word, typo.tiny_px)
    };
    let push_group = |dl: &mut UiDrawList, key: &str, word: &str, x: f32| {
        let kw = push_keycap(
            &mut dl.rects,
            &mut dl.texts,
            key,
            x,
            frect,
            typo,
            theme.text_muted,
            theme,
        );
        let ww = theme.text_width(word, typo.tiny_px);
        dl.texts.push(UiText {
            pos: [
                x + kw + FOOTER_KEY_GAP,
                text_y_centered(frect, typo.tiny_px),
            ],
            text: word.to_owned(),
            color: clean_color(word_color.0),
            font_px: typo.tiny_px,
            max_width: Some(ww.max(1.0)),
            z: 0.22,
        });
    };

    // `esc close` at the right edge, when it fits at all.
    let close_w = group_w("esc", "close");
    let mut left_end = right;
    if right - close_w >= left {
        push_group(dl, "esc", "close", right - close_w);
        left_end = right - close_w - FOOTER_GROUP_GAP;
    }
    let mut x = left;
    let groups: &[(&str, &str)] = if model.scopes.is_empty() {
        &[("↑↓", "move"), ("↵", "run")]
    } else {
        &[("↑↓", "move"), ("↵", "run"), ("⇥", "scope")]
    };
    for &(key, word) in groups {
        let gw = group_w(key, word);
        if x + gw > left_end + 0.01 {
            break;
        }
        push_group(dl, key, word, x);
        x += gw + FOOTER_GROUP_GAP;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries precomputed palette geometry and spans to avoid duplicate layout passes"
)]
fn render_scroll_list(
    dl: &mut UiDrawList,
    model: &PaletteModel,
    geom: &PaletteCardGeometry,
    spans: &[EntrySpan],
    vp: [f32; 4],
    cols: Columns,
    typo: PaletteTypography,
    theme: &ThemeTokens,
    bounds: (f32, f32),
) {
    let scroll = if model.scroll_px.is_finite() {
        model.scroll_px.clamp(0.0, geom.max_scroll_px)
    } else {
        0.0
    };
    let has_scrollbar = geom.max_scroll_px > 0.5 && vp[2] > SCROLLBAR_GUTTER + 24.0;
    let row_w = (vp[2] - if has_scrollbar { SCROLLBAR_GUTTER } else { 0.0 }).max(0.0);
    // With a scope row, the category is what the scope already says: no tags.
    let show_tags = model.show_category_tags && model.scopes.is_empty();

    let first_visible = spans.partition_point(|s| s.y1 <= scroll - 2.0);
    let max_y_local = scroll + vp[3] + 2.0;
    let end_visible =
        first_visible + spans[first_visible..].partition_point(|s| s.y0 < max_y_local);
    let visible_slice = &spans[first_visible..end_visible];
    let vis_n = visible_slice.len();
    let mut clip = UiClipRegion {
        rect: vp,
        rects: Vec::with_capacity(3 + vis_n * 4),
        texts: Vec::with_capacity(vis_n * 5 + 1),
    };

    // The widest keycap group and the widest category tag of the whole list, not of what is
    // in view: the tag column is that wide on every row and stands left of where the widest
    // keycaps would start, so tags line up on both sides and keycaps on their right.
    let (mut keycap_col_w, mut tag_col_w) = (0.0_f32, 0.0_f32);
    for entry in &model.entries {
        if let PaletteEntry::Item {
            category, shortcut, ..
        } = entry
        {
            keycap_col_w = keycap_col_w.max(keycaps_width(&shortcut_keys(shortcut), typo, theme));
            let category = category.trim();
            if show_tags && !category.is_empty() {
                tag_col_w = tag_col_w.max(theme.text_width(category, typo.tiny_px) + 12.0);
            }
        }
    }
    let tag_col_w = tag_col_w.min((row_w * 0.32).max(24.0));

    if model.entries.is_empty() && !model.rename_mode && vp[2] > 40.0 && vp[3] >= typo.font_px {
        let msg = "No matching commands";
        let tw = theme.text_width(msg, typo.font_px).min(vp[2] - 16.0);
        let tx = vp[0] + ((vp[2] - tw) * 0.5).max(8.0);
        let ty = vp[1] + (vp[3] * 0.35).min((vp[3] - typo.font_px).max(4.0));
        clip.texts.push(UiText {
            pos: [tx, ty],
            text: theme
                .fit(msg, (vp[2] - 16.0).max(0.0), typo.font_px)
                .into_owned(),
            color: clean_color(theme.text_muted.with_alpha(0.72).0),
            font_px: typo.font_px,
            max_width: Some((vp[2] - 16.0).max(0.0)),
            z: 0.24,
        });
    }

    for &span in visible_slice {
        let sy0 = vp[1] + span.y0 - scroll;
        let sy1 = vp[1] + span.y1 - scroll;
        if sy1 <= vp[1] - 2.0 || sy0 >= vp[1] + vp[3] + 2.0 {
            continue;
        }
        let row_rect = [vp[0], sy0, row_w, (sy1 - sy0).max(0.0)];
        let content_x = row_rect[0] + ROW_PAD_X;
        let row_right = row_rect[0] + row_rect[2] - ROW_PAD_X;

        match &model.entries[span.entry_idx] {
            PaletteEntry::Header(title) => {
                let heading = title.trim().to_uppercase();
                let room = (row_right - content_x).max(0.0);
                if !heading.is_empty() && room > 6.0 {
                    clip.texts.push(UiText {
                        pos: [content_x, text_y_centered(row_rect, typo.tiny_px)],
                        text: theme.fit(&heading, room, typo.tiny_px).into_owned(),
                        color: clean_color(theme.text_muted.with_alpha(0.76).0),
                        font_px: typo.tiny_px,
                        max_width: Some(room),
                        z: 0.22,
                    });
                }
            }
            PaletteEntry::Item {
                index,
                label,
                category,
                shortcut,
                glyph,
            } => {
                let is_selected = *index == model.selected;
                let is_hovered = !is_selected && model.hovered == Some(*index);

                if is_selected {
                    clip.rects.push(UiRect {
                        rect: row_rect,
                        fill: clean_color(theme.bg_selected.with_alpha(0.92).0),
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(theme.radius_sm, row_rect),
                        corners: 0,
                        z: 0.16,
                    });
                    if row_w > 12.0 && row_rect[3] > 10.0 {
                        let pip = [
                            row_rect[0] + 3.0,
                            row_rect[1] + 6.0,
                            2.5,
                            (row_rect[3] - 12.0).max(4.0),
                        ];
                        clip.rects.push(UiRect {
                            rect: pip,
                            fill: clean_color(theme.accent.0),
                            border: [0.0; 4],
                            border_width: 0.0,
                            radius: safe_radius(1.25, pip),
                            corners: 0,
                            z: 0.20,
                        });
                    }
                } else if is_hovered {
                    clip.rects.push(UiRect {
                        rect: row_rect,
                        fill: clean_color(theme.bg_raised.with_alpha(0.46).0),
                        border: [0.0; 4],
                        border_width: 0.0,
                        radius: safe_radius(theme.radius_sm, row_rect),
                        corners: 0,
                        z: 0.16,
                    });
                }

                // Leading glyph, centred in its column.
                let glyph = glyph.trim();
                if cols.glyph_w > 0.0 && !glyph.is_empty() && row_right - content_x > cols.glyph_w {
                    let gw = theme.text_width(glyph, typo.font_px).min(cols.glyph_w);
                    clip.texts.push(UiText {
                        pos: [
                            content_x + (cols.glyph_w - gw) * 0.5,
                            text_y_centered(row_rect, typo.font_px),
                        ],
                        text: theme.fit(glyph, cols.glyph_w, typo.font_px).into_owned(),
                        color: clean_color(if is_selected {
                            theme.accent.0
                        } else {
                            theme.text_muted.with_alpha(0.65).0
                        }),
                        font_px: typo.font_px,
                        max_width: Some(cols.glyph_w),
                        z: 0.24,
                    });
                }
                let label_x = content_x + (cols.label_x - cols.content_x);
                let mut right_x = row_right;

                // Right-aligned keycaps, one per key.
                let keys = shortcut_keys(shortcut);
                let caps_w = keycaps_width(&keys, typo, theme);
                if !keys.is_empty() && right_x - caps_w > label_x + 36.0 {
                    let key_color = if is_selected {
                        theme.text_primary.with_alpha(0.88)
                    } else {
                        theme.text_muted.with_alpha(0.92)
                    };
                    let mut kx = right_x - caps_w;
                    for key in &keys {
                        let kw = push_keycap(
                            &mut clip.rects,
                            &mut clip.texts,
                            key,
                            kx,
                            row_rect,
                            typo,
                            key_color,
                            theme,
                        );
                        kx += kw + KEYCAP_GAP;
                    }
                    right_x -= caps_w + 8.0;
                }

                // Quiet category tag during flat search without a scope row: one column, as
                // wide on every row, its text starting at one edge.
                let cat_trim = category.trim();
                let tag_x = row_right - keycap_col_w - 8.0 - tag_col_w;
                if show_tags && tag_col_w > 0.0 && tag_x > label_x + 48.0 {
                    if !cat_trim.is_empty() {
                        let badge_h = (row_rect[3] - 10.0).clamp(16.0, 22.0);
                        let crect = [
                            tag_x,
                            row_rect[1] + (row_rect[3] - badge_h) * 0.5,
                            tag_col_w,
                            badge_h,
                        ];
                        clip.rects.push(UiRect {
                            rect: crect,
                            fill: clean_color(theme.bg_raised.with_alpha(0.36).0),
                            border: [0.0; 4],
                            border_width: 0.0,
                            radius: safe_radius(4.0, crect),
                            corners: 0,
                            z: 0.18,
                        });
                        let room = (tag_col_w - 12.0).max(0.0);
                        clip.texts.push(UiText {
                            pos: [tag_x + 6.0, text_y_centered(crect, typo.tiny_px)],
                            text: theme.fit(cat_trim, room, typo.tiny_px).into_owned(),
                            color: clean_color(theme.text_muted.with_alpha(0.84).0),
                            font_px: typo.tiny_px,
                            max_width: Some(room),
                            z: 0.24,
                        });
                    }
                    right_x = right_x.min(tag_x - 8.0);
                }

                // Command label.
                let label_max_w = (right_x - label_x).max(0.0);
                if label_max_w > 6.0 && !label.is_empty() {
                    let color: Color = if is_selected {
                        theme.text_primary
                    } else if is_hovered {
                        theme.text_primary.with_alpha(0.92)
                    } else {
                        theme.text_primary.with_alpha(0.84)
                    };
                    clip.texts.push(UiText {
                        pos: [label_x, text_y_centered(row_rect, typo.font_px)],
                        text: theme.fit(label, label_max_w, typo.font_px).into_owned(),
                        color: clean_color(color.0),
                        font_px: typo.font_px,
                        max_width: Some(label_max_w),
                        z: 0.24,
                    });
                }

                // Strictly clip the hit box to `vp` so partially scrolled items never steal clicks
                // outside the scroll viewport.
                dl.push_clipped_hit_box(join_prefix_u64("palette:", *index as u64), row_rect, vp);
            }
        }
    }

    if !clip.rects.is_empty() || !clip.texts.is_empty() {
        dl.clips.push(clip);
    }

    // Slim 4px rounded scrollbar thumb when content overflows `vp`.
    if has_scrollbar {
        let _ = crate::scroll::paint_scrollbar(
            dl,
            vp,
            geom.content_height,
            scroll,
            bounds,
            theme,
            0.28,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_draw_list;

    fn item(
        index: usize,
        label: &str,
        category: &str,
        shortcut: &str,
        glyph: &str,
    ) -> PaletteEntry {
        PaletteEntry::Item {
            index,
            label: label.into(),
            category: category.into(),
            shortcut: shortcut.into(),
            glyph: glyph.into(),
        }
    }

    fn sample_grouped_palette() -> PaletteModel {
        let mut entries = vec![
            PaletteEntry::Header("Recent".into()),
            item(0, "Spawn Agent", "Fleet & Terminals", "Super+A", "◆"),
            PaletteEntry::Header("Fleet & Terminals".into()),
        ];
        for i in 1..25 {
            entries.push(item(
                i,
                &format!("Command Action {i:02}"),
                if i < 12 {
                    "Fleet & Terminals"
                } else {
                    "Windows & Layout"
                },
                &if i % 3 == 0 {
                    format!("Super+{i}")
                } else {
                    String::new()
                },
                "›",
            ));
        }
        PaletteModel {
            entries,
            selected: 0,
            hovered: Some(1),
            filtered_count: 25,
            total_count: 25,
            show_category_tags: false,
            ..PaletteModel::default()
        }
    }

    /// The seven scopes Stage's palette offers, `active` the one shown.
    fn omnibus_scopes(active: &str) -> Vec<PaletteScopeChip> {
        [
            ("all", "", "All"),
            ("recent", "", "Recent"),
            ("fleet", "@", "Fleet"),
            ("layout", "", "Layout"),
            ("view", "#", "View"),
            ("repos", "/", "Repos"),
            ("run", ">", "Run"),
        ]
        .into_iter()
        .map(|(id, prefix, label)| PaletteScopeChip {
            id: id.into(),
            prefix: prefix.into(),
            label: label.into(),
            active: id == active,
        })
        .collect()
    }

    fn omnibus_search() -> PaletteModel {
        PaletteModel {
            query: "split".into(),
            query_cursor: Some(5),
            entries: vec![
                item(
                    0,
                    "Split Terminal Right (Vertical)",
                    "Fleet & Terminals",
                    "Super+D",
                    "◧",
                ),
                item(
                    1,
                    "Split Terminal Down (Horizontal)",
                    "Fleet & Terminals",
                    "Shift+Super+D",
                    "⬓",
                ),
                item(2, "Zoom In Content", "View & Workspaces", "Super++", "⊕"),
            ],
            selected: 1,
            filtered_count: 3,
            total_count: 41,
            show_category_tags: true,
            scopes: omnibus_scopes("fleet"),
            ..PaletteModel::default()
        }
    }

    fn hit<'a>(dl: &'a UiDrawList, id: &str) -> &'a UiHitBox {
        dl.hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("no hit box {id}"))
    }

    fn all_texts(dl: &UiDrawList) -> Vec<&UiText> {
        dl.texts
            .iter()
            .chain(dl.clips.iter().flat_map(|c| c.texts.iter()))
            .collect()
    }

    fn all_rects(dl: &UiDrawList) -> Vec<&UiRect> {
        dl.rects
            .iter()
            .chain(dl.clips.iter().flat_map(|c| c.rects.iter()))
            .collect()
    }

    fn text<'a>(dl: &'a UiDrawList, s: &str) -> &'a UiText {
        all_texts(dl)
            .into_iter()
            .find(|t| t.text == s)
            .unwrap_or_else(|| panic!("no text {s:?}"))
    }

    /// The smallest rect holding `t`'s top-left corner (its keycap, chip or pill).
    fn box_of<'a>(dl: &'a UiDrawList, t: &UiText) -> &'a UiRect {
        let (x, y) = (t.pos[0] + 0.5, t.pos[1] + 0.5);
        all_rects(dl)
            .into_iter()
            .filter(|r| {
                let [rx, ry, rw, rh] = r.rect;
                x >= rx && x <= rx + rw && y >= ry && y <= ry + rh
            })
            .min_by(|a, b| (a.rect[2] * a.rect[3]).total_cmp(&(b.rect[2] * b.rect[3])))
            .unwrap_or_else(|| panic!("nothing under {:?}", t.text))
    }

    #[test]
    fn shortcut_keys_split_on_plus_and_keep_a_plus_key() {
        assert_eq!(shortcut_keys("Shift+Super+D"), ["Shift", "Super", "D"]);
        assert_eq!(shortcut_keys("Super++"), ["Super", "+"]);
        assert_eq!(shortcut_keys("Ctrl+Super+="), ["Ctrl", "Super", "="]);
        assert_eq!(shortcut_keys("Super+Enter"), ["Super", "Enter"]);
        assert_eq!(shortcut_keys("+"), ["+"]);
        assert_eq!(shortcut_keys(" Alt + 1 "), ["Alt", "1"]);
        assert_eq!(shortcut_keys("exec"), ["exec"]);
        assert_eq!(shortcut_keys("⌘⇧D"), ["⌘⇧D"]);
        assert!(shortcut_keys("").is_empty());
        assert!(shortcut_keys("   ").is_empty());
    }

    #[test]
    fn grouped_palette_top_anchors_and_emits_clip_region_and_scrollbar() {
        let theme = ThemeTokens::dark();
        let model = sample_grouped_palette();
        let vp_size = (1600.0, 1000.0);

        let metrics = palette_list_metrics(&model, vp_size, &theme);
        assert_eq!(metrics.card_rect[2], PALETTE_DEFAULT_WIDTH);
        assert_eq!(metrics.card_rect[3], PALETTE_DEFAULT_HEIGHT);
        // Horizontally centered and top-anchored around 14.5% of viewport height.
        assert!((metrics.card_rect[0] - 510.0).abs() <= 1.0);
        assert!((metrics.card_rect[1] - 145.0).abs() <= 2.0);
        assert!(metrics.max_scroll_px > 100.0);
        let (y0, y1) = metrics.item_y_span(0).expect("item 0 span");
        assert!(y1 > y0);
        assert!(metrics.item_y_span(999).is_none());

        let dl = build_palette(&model, vp_size, &theme);
        validate_draw_list(&dl).expect("grouped palette valid");

        // Backdrop & card shield order (the footer has no hit box of its own).
        let card = metrics.card_rect;
        assert_eq!(dl.hit_test(10.0, 10.0), Some("palette:backdrop"));
        assert_eq!(
            dl.hit_test(card[0] + 2.0, card[1] + card[3] - 2.0),
            Some("palette:card")
        );

        // Exactly one clip region matching `metrics.viewport_rect`.
        assert_eq!(dl.clips.len(), 1);
        assert_eq!(dl.clips[0].rect, metrics.viewport_rect);
        // Uppercase section headers appear inside clipped texts.
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "RECENT"));
        assert!(dl.clips[0]
            .texts
            .iter()
            .any(|t| t.text == "FLEET & TERMINALS"));
        // Slim 4px scrollbar thumb present in unclipped rects.
        assert!(dl
            .rects
            .iter()
            .any(|r| (r.rect[2] - crate::scroll::SCROLLBAR_WIDTH_PX).abs() < 0.05));
        // Count badge and the keycap footer; no scopes, so no `⇥ scope`.
        assert!(dl.texts.iter().any(|t| t.text == "25 / 25"));
        for word in ["↑↓", "move", "↵", "run", "esc", "close"] {
            assert!(dl.texts.iter().any(|t| t.text == word), "no {word:?}");
        }
        assert!(!dl.texts.iter().any(|t| t.text == "scope"));
    }

    #[test]
    fn mid_pixel_scroll_clips_hit_boxes_strictly_inside_viewport() {
        let theme = ThemeTokens::dark();
        let mut model = sample_grouped_palette();
        model.scroll_px = 147.5;
        let vp_size = (1600.0, 1000.0);

        let metrics = palette_list_metrics(&model, vp_size, &theme);
        let vp = metrics.viewport_rect;
        let dl = build_palette(&model, vp_size, &theme);
        validate_draw_list(&dl).expect("mid-pixel scrolled palette valid");

        let item_hbs: Vec<&UiHitBox> = dl
            .hit_boxes
            .iter()
            .filter(|h| {
                h.id.starts_with("palette:")
                    && h.id
                        .strip_prefix("palette:")
                        .is_some_and(|s| s.chars().all(|c| c.is_ascii_digit()))
            })
            .collect();
        assert!(!item_hbs.is_empty());
        // Every item hit box MUST stay strictly inside `vp` (zero bleed into query or footer!).
        for hb in &item_hbs {
            assert!(
                hb.rect[1] >= vp[1] - 1e-3 && hb.rect[1] + hb.rect[3] <= vp[1] + vp[3] + 1e-3,
                "hit box {} escaped viewport {:?}: {:?}",
                hb.id,
                vp,
                hb.rect
            );
        }
        // Clicking in query bar never hits a scrolled item.
        assert_eq!(
            dl.hit_test(metrics.card_rect[0] + 40.0, metrics.card_rect[1] + 16.0),
            Some("palette:query")
        );
        // At least one clipped item rect extends partially above or below `vp` (true sub-pixel scroll).
        assert!(
            dl.clips[0]
                .texts
                .iter()
                .any(|t| t.pos[1] < vp[1] || t.pos[1] + t.font_px > vp[1] + vp[3]),
            "mid-pixel scroll should include partially intersecting clipped row"
        );
    }

    #[test]
    fn without_scopes_a_search_shows_category_tags_and_rename_mode_is_compact() {
        let theme = ThemeTokens::warm();
        let search = PaletteModel {
            query: "split".into(),
            query_cursor: Some(3),
            entries: vec![item(0, "Split Right", "Windows & Layout", "Super+D", "")],
            selected: 0,
            filtered_count: 1,
            total_count: 42,
            show_category_tags: true,
            ..PaletteModel::default()
        };
        let dl = build_palette(&search, (1600.0, 1000.0), &theme);
        validate_draw_list(&dl).expect("filtered search palette valid");
        assert!(dl.texts.iter().any(|t| t.text == "1 / 42"));
        assert!(dl.clips[0]
            .texts
            .iter()
            .any(|t| t.text == "Windows & Layout"));
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "Super"));
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "D"));
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with(PALETTE_SCOPE_HIT_PREFIX)));

        // Rename mode shrinks card height compactly, and shows no scope row even when given one.
        let rename = PaletteModel {
            query: "my-shell".into(),
            entries: vec![item(0, "Rename terminal to \"my-shell\"", "", "Enter", "")],
            selected: 0,
            rename_mode: true,
            scopes: omnibus_scopes("all"),
            ..PaletteModel::default()
        };
        let rm = palette_list_metrics(&rename, (1600.0, 1000.0), &theme);
        assert!(
            rm.card_rect[3] < 200.0,
            "rename mode should stay compact: {}",
            rm.card_rect[3]
        );
        let dl = build_palette(&rename, (1600.0, 1000.0), &theme);
        validate_draw_list(&dl).expect("rename palette valid");
        assert!(!dl
            .hit_boxes
            .iter()
            .any(|h| h.id.starts_with(PALETTE_SCOPE_HIT_PREFIX)));
        assert!(dl.texts.iter().any(|t| t.text == "↵ rename  ·  Esc cancel"));
        assert!(!dl.texts.iter().any(|t| t.text == "esc"));
    }

    #[test]
    fn omnibus_has_a_tall_query_row_a_scope_row_and_no_tags() {
        let theme = ThemeTokens::dark();
        let model = omnibus_search();
        let size = (1440.0, 900.0);
        let dl = build_palette(&model, size, &theme);
        validate_draw_list(&dl).expect("omnibus palette valid");
        let card = palette_list_metrics(&model, size, &theme).card_rect;

        // The query row is 44 px at the default font, right under the card's top edge.
        let query = hit(&dl, "palette:query").rect;
        assert_eq!(query[3], 44.0);
        assert_eq!(query[1], card[1] + 1.0);
        let prompt = text(&dl, "›");
        assert_eq!(prompt.color, clean_color(theme.accent.0));

        // One 22 px chip per scope, in a row under the query row, left to right.
        let chips: Vec<[f32; 4]> = model
            .scopes
            .iter()
            .map(|c| hit(&dl, &format!("palette:scope:{}", c.id)).rect)
            .collect();
        assert_eq!(chips.len(), 7);
        for pair in chips.windows(2) {
            assert!(pair[0][0] + pair[0][2] <= pair[1][0], "{pair:?}");
            assert_eq!(pair[0][1], pair[1][1]);
        }
        assert_eq!(chips[0][3], 22.0);
        assert!(chips[0][1] >= query[1] + query[3] + 1.0);
        // Only the active chip is filled; its label is primary, the others muted, and a
        // prefix is dimmer than its label.
        let fleet = text(&dl, "Fleet");
        assert_eq!(box_of(&dl, fleet).fill, clean_color(theme.bg_selected.0));
        assert_eq!(fleet.color, clean_color(theme.text_primary.0));
        assert_eq!(text(&dl, "Layout").color, clean_color(theme.text_muted.0));
        assert!(text(&dl, "@").color[3] < text(&dl, "View").color[3]);
        let in_row = |r: &&UiRect| r.rect[1] >= chips[0][1] && r.rect[1] < chips[0][1] + 22.0;
        let filled = all_rects(&dl).into_iter().filter(in_row).count();
        assert_eq!(filled, 1, "only the active chip is filled");

        // With scopes, no category tags, whatever `show_category_tags` says.
        assert!(!all_texts(&dl)
            .iter()
            .any(|t| t.text == "Fleet & Terminals" || t.text == "View & Workspaces"));
        // The list starts under the scope row.
        let vp = palette_list_metrics(&model, size, &theme).viewport_rect;
        assert!(vp[1] >= chips[0][1] + chips[0][3] + 7.0);
    }

    #[test]
    fn rows_have_a_glyph_column_and_one_keycap_per_key() {
        let theme = ThemeTokens::dark();
        let model = omnibus_search();
        let dl = build_palette(&model, (1440.0, 900.0), &theme);

        // The glyphs share a column, centred alike; the selected row's is in the accent.
        let glyphs: Vec<&UiText> = ["◧", "⬓", "⊕"].iter().map(|g| text(&dl, g)).collect();
        let centre = |t: &UiText| t.pos[0] + theme.text_width(&t.text, t.font_px) * 0.5;
        for g in &glyphs {
            assert!((centre(g) - centre(glyphs[0])).abs() < 0.01, "{:?}", g.text);
        }
        assert_eq!(glyphs[1].color, clean_color(theme.accent.0));
        assert_ne!(glyphs[0].color, glyphs[1].color);

        // Labels start together, where the query does, past the glyph column.
        let labels = [
            text(&dl, "Split Terminal Right (Vertical)"),
            text(&dl, "Split Terminal Down (Horizontal)"),
        ];
        assert_eq!(labels[0].pos[0], labels[1].pos[0]);
        assert_eq!(labels[0].pos[0], text(&dl, "split").pos[0]);
        assert!(labels[0].pos[0] > glyphs[0].pos[0] + 9.0);

        // `Shift+Super+D` is three outlined keycaps, 3 px apart, ending at the row's edge;
        // `Super++` is `Super` and `+`.
        let row = hit(&dl, "palette:1").rect;
        let caps: Vec<&UiRect> = all_texts(&dl)
            .into_iter()
            .filter(|t| t.pos[1] > row[1] && t.pos[1] < row[1] + row[3])
            .filter(|t| ["Shift", "Super", "D"].contains(&t.text.as_str()))
            .map(|t| box_of(&dl, t))
            .collect();
        assert_eq!(caps.len(), 3);
        for pair in caps.windows(2) {
            assert!((pair[1].rect[0] - (pair[0].rect[0] + pair[0].rect[2]) - 3.0).abs() < 0.01);
        }
        for cap in &caps {
            assert_eq!(cap.rect[3], 18.0);
            assert_eq!(cap.fill[3], 0.0, "outlined, not filled");
            assert_eq!(cap.border_width, 1.0);
            assert_eq!(cap.radius, 4.0);
        }
        assert!((caps[2].rect[0] + caps[2].rect[2] - (row[0] + row[2] - 10.0)).abs() < 0.01);
        let zoom = hit(&dl, "palette:2").rect;
        assert!(all_texts(&dl)
            .iter()
            .any(|t| t.text == "+" && t.pos[1] > zoom[1] && t.pos[1] < zoom[1] + zoom[3]));
        // Every keycap ends where the count above them ends.
        let count = text(&dl, "3 / 41");
        let count_end = count.pos[0] + theme.text_width(&count.text, count.font_px);
        assert!((count_end - (caps[2].rect[0] + caps[2].rect[2])).abs() < 0.01);
    }

    #[test]
    fn the_footer_is_keycaps_with_close_at_the_right() {
        let theme = ThemeTokens::dark();
        let model = omnibus_search();
        let dl = build_palette(&model, (1440.0, 900.0), &theme);
        let card = palette_list_metrics(&model, (1440.0, 900.0), &theme).card_rect;
        let footer_mid = card[1] + card[3] - 1.0 - 14.0;
        let words = ["↑↓", "move", "↵", "run", "⇥", "scope", "esc", "close"];
        let xs: Vec<f32> = words
            .iter()
            .map(|w| {
                let t = text(&dl, w);
                assert!((t.pos[1] + t.font_px * 0.5 - footer_mid).abs() < 1.0, "{w}");
                t.pos[0]
            })
            .collect();
        assert!(xs.windows(2).all(|p| p[0] < p[1]), "{xs:?}");
        // Keys sit in outlined keycaps; `close` ends 13 px in from the card's edge.
        for key in ["↑↓", "↵", "⇥", "esc"] {
            assert_eq!(box_of(&dl, text(&dl, key)).border_width, 1.0, "{key}");
        }
        let close = text(&dl, "close");
        let end = close.pos[0] + theme.text_width("close", close.font_px);
        assert!((card[0] + card[2] - 13.0 - end).abs() < 0.01, "{end}");
        // A model's own footer hint replaces the keycaps.
        let hinted = PaletteModel {
            footer_hint: "↑↓ move  ·  ↵ run  ·  Esc close".into(),
            ..model
        };
        let dl = build_palette(&hinted, (1440.0, 900.0), &theme);
        assert!(dl.texts.iter().any(|t| t.text == hinted.footer_hint));
        assert!(!dl.texts.iter().any(|t| t.text == "esc"));
    }

    #[test]
    fn the_card_floats_on_a_soft_shadow_between_scrim_and_card() {
        let theme = ThemeTokens::dark();
        let model = omnibus_search();
        let dl = build_palette(&model, (1440.0, 900.0), &theme);
        let card = palette_list_metrics(&model, (1440.0, 900.0), &theme).card_rect;
        assert_eq!(dl.shadows.len(), 1);
        let s = dl.shadows[0];
        assert_eq!(s.rect, [card[0], card[1] + 6.0, card[2], card[3]]);
        assert_eq!(s.color, [0.0, 0.0, 0.0, 0.44]);
        assert_eq!(s.blur, 24.0);
        // Its corners are the card's: `radius_md + 3`, at most 14.
        let card_rect = dl.rects.iter().find(|r| r.rect == card).expect("the card");
        assert_eq!(card_rect.radius, 11.0);
        assert_eq!(s.radius, card_rect.radius);
        let scrim = dl.rects[0];
        assert!(scrim.z < s.z && s.z < card_rect.z);
    }

    #[test]
    fn scope_chips_that_do_not_fit_are_left_out_whole() {
        let theme = ThemeTokens::dark();
        let mut model = omnibus_search();
        model.card_width = PALETTE_MIN_WIDTH;
        model
            .scopes
            .iter_mut()
            .for_each(|c| c.label = format!("{} scope", c.label));
        for size in [(360.0, 640.0), (1440.0, 900.0)] {
            let dl = build_palette(&model, size, &theme);
            validate_draw_list(&dl).expect("narrow palette valid");
            let card = palette_list_metrics(&model, size, &theme).card_rect;
            let chips: Vec<&UiHitBox> = dl
                .hit_boxes
                .iter()
                .filter(|h| h.id.starts_with(PALETTE_SCOPE_HIT_PREFIX))
                .collect();
            assert!(!chips.is_empty() && chips.len() < 7, "{}", chips.len());
            for c in chips {
                assert!(c.rect[0] + c.rect[2] <= card[0] + card[2] - 11.0 + 0.01);
            }
        }
    }

    #[test]
    fn degenerate_and_custom_card_sizes_always_validate() {
        let theme = ThemeTokens::high_contrast();
        for mut model in [sample_grouped_palette(), omnibus_search()] {
            model.card_width = 700.0;
            model.card_height = 640.0;

            for (w, h) in [
                (0.0, 0.0),
                (-20.0, 400.0),
                (f32::NAN, 600.0),
                (100.0, 80.0),
                (360.0, 280.0),
                (1280.0, 720.0),
                (1920.0, 1080.0),
            ] {
                let dl = build_palette(&model, (w, h), &theme);
                validate_draw_list(&dl)
                    .unwrap_or_else(|e| panic!("palette invalid at ({w}, {h}): {e}"));
            }
        }

        // Empty search renders calm empty state without crashing.
        let empty = PaletteModel {
            query: "zzzzz".into(),
            total_count: 30,
            ..PaletteModel::default()
        };
        let dl_empty = build_palette(&empty, (1280.0, 720.0), &theme);
        validate_draw_list(&dl_empty).expect("empty search valid");
        assert!(dl_empty.clips[0]
            .texts
            .iter()
            .any(|t| t.text == "No matching commands"));
    }

    #[test]
    fn palette_serde_roundtrip_and_defaults() {
        let empty: PaletteModel = serde_json::from_str("{}").expect("default palette json");
        assert_eq!(empty.card_width, PALETTE_DEFAULT_WIDTH);
        assert_eq!(empty.card_height, PALETTE_DEFAULT_HEIGHT);
        assert!(empty.entries.is_empty() && empty.scopes.is_empty());

        // An item without a glyph, and a chip with only an id, read as empty ones.
        let old: PaletteEntry = serde_json::from_str(
            r#"{"item":{"index":3,"label":"New Terminal","shortcut":"Super+T"}}"#,
        )
        .expect("an item without a glyph");
        assert_eq!(old, item(3, "New Terminal", "", "Super+T", ""));
        let chip: PaletteScopeChip = serde_json::from_str(r#"{"id":"all"}"#).expect("a chip");
        assert_eq!(chip.label, "");
        assert!(!chip.active);

        for full in [sample_grouped_palette(), omnibus_search()] {
            let json = serde_json::to_string(&full).expect("serialize");
            let back: PaletteModel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, full);
        }
    }
}
