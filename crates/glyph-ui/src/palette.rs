//! Native zero-`egui` grouped, GPU-clipped, pixel-scrolled Command Palette surface.
//!
//! Renders Stage's calm `ui-soft` Command Palette over a full-viewport soft scrim:
//! - Top-anchored (~14.5% from top) centered card with configurable dimensions (`card_width` ×
//!   `card_height`, clamped safely to viewport margins; compact height in `rename_mode`).
//! - Crisp query header (`>` prompt, Unicode-aware caret, placeholder, right-aligned match count).
//! - Hardware-clipped [`UiClipRegion`] list supporting grouped section headers (when browsing) or
//!   flat fuzzy-ranked items with quiet category tags (when searching), true sub-pixel smooth
//!   scrolling, clipped `"palette:<idx>"` hit boxes, and a slim `4px` rounded scrollbar thumb.
//! - Shared [`palette_list_metrics`] geometry helper so [`ScrollState`](crate::scroll::ScrollState)
//!   and [`build_palette`] always agree on viewport bounds, content height, and item spans.

use serde::{Deserialize, Serialize};

use crate::draw::{
    clean_color, clip_to_bounds, join_prefix_u64, safe_border, safe_radius, text_y_centered,
    UiClipRegion, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::{Color, ThemeTokens};

/// Default Command Palette card width in logical pixels.
pub const PALETTE_DEFAULT_WIDTH: f32 = 480.0;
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
        /// Category name rendered as a quiet right-side pill when `show_category_tags` is true.
        #[serde(default)]
        category: String,
        /// Optional shortcut keycap label (e.g. `"Super+T"`, `"Ctrl+K"`).
        #[serde(default)]
        shortcut: String,
    },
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
    /// When true (during search), render quiet category pills beside items.
    pub show_category_tags: bool,
    /// Optional footer hint override (defaults to `"↑↓ move  ·  ↵ run  ·  Esc close"` when empty).
    pub footer_hint: String,
    /// Compact layout for inline window/session rename mode.
    pub rename_mode: bool,
    /// Desired card width in logical px (`0.0` defaults to [`PALETTE_DEFAULT_WIDTH`]).
    #[serde(default = "default_card_width")]
    pub card_width: f32,
    /// Desired card height in logical px (`0.0` defaults to [`PALETTE_DEFAULT_HEIGHT`]).
    #[serde(default = "default_card_height")]
    pub card_height: f32,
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
        }
    }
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
const LIST_PAD_Y: f32 = 6.0;
const SCROLLBAR_GUTTER: f32 = crate::scroll::SCROLLBAR_GUTTER_PX;

#[derive(Clone, Copy)]
struct PaletteTypography {
    font_px: f32,
    query_px: f32,
    tiny_px: f32,
    query_h: f32,
    header_row_h: f32,
    item_row_h: f32,
    footer_h: f32,
}

impl PaletteTypography {
    fn from_theme(theme: &ThemeTokens) -> Self {
        let font_px = clean_non_neg(theme.font_px).clamp(10.0, 18.0);
        let query_px = (font_px + 1.0).clamp(11.0, 20.0);
        let tiny_px = (font_px - 2.5).clamp(8.5, 14.0);
        Self {
            font_px,
            query_px,
            tiny_px,
            query_h: (query_px + 18.0).clamp(30.0, 42.0),
            header_row_h: (tiny_px + 10.0).clamp(18.0, 24.0),
            item_row_h: (font_px + 18.0).clamp(28.0, 36.0),
            footer_h: (tiny_px + 14.0).clamp(22.0, 28.0),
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
        match entry {
            PaletteEntry::Header(_) => {
                if i > 0 {
                    y += HEADER_TOP_GAP;
                }
                let y1 = y + typo.header_row_h;
                spans.push(EntrySpan {
                    entry_idx: i,
                    y0: y,
                    y1,
                });
                y = y1 + ROW_GAP;
            }
            PaletteEntry::Item { .. } => {
                let y1 = y + typo.item_row_h;
                spans.push(EntrySpan {
                    entry_idx: i,
                    y0: y,
                    y1,
                });
                y = y1 + ROW_GAP;
            }
        }
    }
    let content_height = (y - ROW_GAP + LIST_PAD_Y).max(0.0);
    (spans, content_height)
}

struct PaletteCardGeometry {
    card_rect: [f32; 4],
    viewport_rect: [f32; 4],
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
    let pad_x = 12.0_f32.min((card_w * 0.06).max(4.0));
    let pad_y = 8.0_f32.min((avail_h * 0.06).max(4.0));
    let chrome_h = pad_y + typo.query_h + 1.0 + 1.0 + typo.footer_h + pad_y;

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

    let vp_x = card_x + pad_x;
    let vp_w = (card_w - pad_x * 2.0).max(0.0);
    let vp_y = card_y + pad_y + typo.query_h + 1.0;
    let vp_h = (card_h - chrome_h).max(0.0);
    let viewport_rect = [vp_x, vp_y, vp_w, vp_h];
    let max_scroll_px = (content_height - vp_h).max(0.0);

    PaletteCardGeometry {
        card_rect: [card_x, card_y, card_w, card_h],
        viewport_rect,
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

    let typo = PaletteTypography::from_theme(theme);
    let mut item_spans = Vec::with_capacity(model.entries.len());
    let content_height = if model.entries.is_empty() {
        0.0
    } else {
        let mut y = LIST_PAD_Y;
        for (i, entry) in model.entries.iter().enumerate() {
            match entry {
                PaletteEntry::Header(_) => {
                    if i > 0 {
                        y += HEADER_TOP_GAP;
                    }
                    y += typo.header_row_h + ROW_GAP;
                }
                PaletteEntry::Item { index, .. } => {
                    let y1 = y + typo.item_row_h;
                    item_spans.push((*index, y, y1));
                    y = y1 + ROW_GAP;
                }
            }
        }
        (y - ROW_GAP + LIST_PAD_Y).max(0.0)
    };
    let geom = palette_card_geometry(model, w, h, content_height, typo);

    PaletteListMetrics {
        card_rect: geom.card_rect,
        viewport_rect: geom.viewport_rect,
        content_height: geom.content_height,
        max_scroll_px: geom.max_scroll_px,
        item_spans,
    }
}

/// Ideal Command Palette card height that displays `rows` executable rows cleanly at `theme`'s sizes.
#[must_use]
pub fn palette_height_for_rows(rows: usize, theme: &ThemeTokens) -> f32 {
    let typo = PaletteTypography::from_theme(theme);
    let pad_y = 8.0_f32;
    let rows_f = rows.max(1) as f32;
    let list_h = LIST_PAD_Y * 2.0 + rows_f * typo.item_row_h + (rows_f - 1.0) * ROW_GAP;
    pad_y + typo.query_h + 1.0 + list_h + 1.0 + typo.footer_h + pad_y
}

/// Build the full-viewport Command Palette overlay (`bg_scrim` backdrop + top-anchored `ui-soft`
/// card + GPU-clipped pixel-scrolled entry list + slim scrollbar + footer).
///
/// Deterministic hit boxes emitted:
/// - `"palette:backdrop"` (full viewport scrim, registered first)
/// - `"palette:card"` (modal card interior shield, registered second)
/// - `"palette:query"` (query input bar)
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
    let typo = PaletteTypography::from_theme(theme);
    let (spans, content_height) = layout_entries(&model.entries, typo);
    let geom = palette_card_geometry(model, w, h, content_height, typo);
    let est_visible = ((geom.viewport_rect[3] / (typo.item_row_h + ROW_GAP)) as usize + 3)
        .min(model.entries.len());
    let mut dl = UiDrawList::with_capacity(w, h, 6, 4, 4 + est_visible);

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

    // 2. Top-anchored opaque `ui-soft` card (second hit box shields dead-space clicks inside card).
    let Some(card) = clip_to_bounds(geom.card_rect, bounds) else {
        return dl;
    };
    dl.rects.push(UiRect {
        rect: card,
        fill: clean_color(theme.bg_panel.with_alpha(1.0).0),
        border: clean_color(theme.border_subtle.with_alpha(0.65).0),
        border_width: safe_border(1.0, card),
        radius: safe_radius(theme.radius_md.max(8.0), card),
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

    let pad_x = 12.0_f32.min((card[2] * 0.06).max(4.0));
    let pad_y = 8.0_f32.min((card[3] * 0.06).max(4.0));
    let inner_x = card[0] + pad_x;
    let inner_w = (card[2] - pad_x * 2.0).max(0.0);

    // 3. Query input row.
    let query_h = typo.query_h.min((card[3] - pad_y * 2.0).max(0.0));
    if let Some(qrect) = clip_to_bounds([inner_x, card[1] + pad_y, inner_w, query_h], bounds) {
        render_query_row(&mut dl, model, qrect, typo, theme, bounds);
        dl.hit_boxes.push(UiHitBox {
            id: "palette:query".to_owned(),
            rect: qrect,
        });
    }

    // Top hairline divider between query and scrollable list.
    let top_div_y = card[1] + pad_y + query_h;
    if top_div_y + 1.0 < card[1] + card[3] - pad_y {
        push_divider(&mut dl, [inner_x, top_div_y, inner_w, 1.0], theme, bounds);
    }

    // 4. Hardware-clipped scrollable viewport (`UiClipRegion`).
    if let Some(vp) = clip_to_bounds(geom.viewport_rect, bounds) {
        dl.hit_boxes.push(UiHitBox {
            id: "palette:scroll_area".to_owned(),
            rect: vp,
        });
        render_scroll_list(&mut dl, model, &geom, &spans, vp, typo, theme, bounds);
    }

    // 5. Slim footer divider & keyboard hints.
    let footer_y = card[1] + card[3] - pad_y - typo.footer_h;
    let bot_div_y = footer_y - 1.0;
    if bot_div_y >= top_div_y + 1.0 {
        push_divider(&mut dl, [inner_x, bot_div_y, inner_w, 1.0], theme, bounds);
    }
    if footer_y >= top_div_y + 2.0 {
        if let Some(frect) = clip_to_bounds([inner_x, footer_y, inner_w, typo.footer_h], bounds) {
            let hint = if !model.footer_hint.trim().is_empty() {
                model.footer_hint.trim()
            } else if model.rename_mode {
                "↵ rename  ·  Esc cancel"
            } else {
                "↑↓ move  ·  ↵ run  ·  Esc close"
            };
            let hint_max = (frect[2] - 8.0).max(0.0);
            if hint_max > 12.0 {
                dl.texts.push(UiText {
                    pos: [frect[0] + 4.0, text_y_centered(frect, typo.tiny_px)],
                    text: theme.fit(hint, hint_max, typo.tiny_px).into_owned(),
                    color: clean_color(theme.text_muted.with_alpha(0.78).0),
                    font_px: typo.tiny_px,
                    max_width: Some(hint_max),
                    z: 0.22,
                });
            }
        }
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

fn render_query_row(
    dl: &mut UiDrawList,
    model: &PaletteModel,
    qrect: [f32; 4],
    typo: PaletteTypography,
    theme: &ThemeTokens,
    bounds: (f32, f32),
) {
    let prompt = ">";
    let prompt_w = theme.text_width(prompt, typo.query_px) + 8.0;
    let prompt_x = qrect[0] + 4.0;
    if qrect[2] > prompt_w + 8.0 {
        dl.texts.push(UiText {
            pos: [prompt_x, text_y_centered(qrect, typo.query_px)],
            text: prompt.to_owned(),
            color: clean_color(theme.accent.0),
            font_px: typo.query_px,
            max_width: Some(prompt_w),
            z: 0.24,
        });
    }

    // Right-aligned match count badge (`"12 / 64"`) when browsing or searching.
    let mut right_x = qrect[0] + qrect[2] - 4.0;
    if !model.rename_mode && (model.total_count > 0 || model.filtered_count > 0) {
        let count_text = if model.total_count > 0 {
            format!("{} / {}", model.filtered_count, model.total_count)
        } else {
            model.filtered_count.to_string()
        };
        let count_w = theme.text_width(&count_text, typo.tiny_px) + 4.0;
        if right_x - count_w > prompt_x + prompt_w + 48.0 {
            let cx = right_x - count_w;
            dl.texts.push(UiText {
                pos: [cx, text_y_centered(qrect, typo.tiny_px)],
                text: count_text,
                color: clean_color(theme.text_muted.with_alpha(0.75).0),
                font_px: typo.tiny_px,
                max_width: Some(count_w),
                z: 0.24,
            });
            right_x = cx - 8.0;
        }
    }

    let text_x = prompt_x + prompt_w;
    let text_max_w = (right_x - text_x).max(0.0);
    let text_y = text_y_centered(qrect, typo.query_px);

    if text_max_w > 4.0 {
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

    let first_visible = spans.partition_point(|s| s.y1 <= scroll - 2.0);
    let max_y_local = scroll + vp[3] + 2.0;
    let end_visible =
        first_visible + spans[first_visible..].partition_point(|s| s.y0 < max_y_local);
    let visible_slice = &spans[first_visible..end_visible];
    let vis_n = visible_slice.len();
    let per_row_badges = 1 + usize::from(model.show_category_tags);
    let mut clip = UiClipRegion {
        rect: vp,
        rects: Vec::with_capacity(3 + vis_n * per_row_badges),
        texts: Vec::with_capacity(vis_n * (1 + per_row_badges) + 1),
    };

    // The widest keycap and the widest category tag of the whole list, not of what is in
    // view: the tag column is that wide on every row and stands left of where the widest
    // keycap would start, so tags line up on both sides and keycaps on their right.
    let (mut keycap_col_w, mut tag_col_w) = (0.0_f32, 0.0_f32);
    for entry in &model.entries {
        if let PaletteEntry::Item {
            category, shortcut, ..
        } = entry
        {
            let (shortcut, category) = (shortcut.trim(), category.trim());
            if !shortcut.is_empty() {
                keycap_col_w = keycap_col_w.max(theme.text_width(shortcut, typo.tiny_px) + 12.0);
            }
            if model.show_category_tags && !category.is_empty() {
                tag_col_w = tag_col_w.max(theme.text_width(category, typo.tiny_px) + 12.0);
            }
        }
    }
    let keycap_col_w = keycap_col_w.min((row_w * 0.34).max(24.0));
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

        match &model.entries[span.entry_idx] {
            PaletteEntry::Header(title) => {
                let heading = title.trim().to_ascii_uppercase();
                if !heading.is_empty() && row_w > 16.0 {
                    clip.texts.push(UiText {
                        pos: [row_rect[0] + 10.0, text_y_centered(row_rect, typo.tiny_px)],
                        text: theme
                            .fit(&heading, (row_w - 16.0).max(0.0), typo.tiny_px)
                            .into_owned(),
                        color: clean_color(theme.text_muted.with_alpha(0.76).0),
                        font_px: typo.tiny_px,
                        max_width: Some((row_w - 16.0).max(0.0)),
                        z: 0.22,
                    });
                }
            }
            PaletteEntry::Item {
                index,
                label,
                category,
                shortcut,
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
                            row_rect[1] + 5.0,
                            2.5,
                            (row_rect[3] - 10.0).max(4.0),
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

                let left_x = row_rect[0] + 12.0;
                let mut right_x = row_rect[0] + row_rect[2] - 8.0;
                let badge_h = (row_rect[3] - 10.0).clamp(16.0, 22.0);
                let badge_y = row_rect[1] + (row_rect[3] - badge_h) * 0.5;

                // Right-aligned shortcut keycap badge.
                let shortcut_trim = shortcut.trim();
                if !shortcut_trim.is_empty() && right_x - left_x > 64.0 {
                    let shortcut_text_w = theme.text_width(shortcut_trim, typo.tiny_px);
                    let badge_w = (shortcut_text_w + 12.0).min((row_w * 0.34).max(24.0));
                    if right_x - badge_w > left_x + 36.0 {
                        let bx = right_x - badge_w;
                        let brect = [bx, badge_y, badge_w, badge_h];
                        clip.rects.push(UiRect {
                            rect: brect,
                            fill: clean_color(theme.bg_raised.with_alpha(0.62).0),
                            border: clean_color(theme.border_subtle.with_alpha(0.45).0),
                            border_width: safe_border(1.0, brect),
                            radius: safe_radius(4.0, brect),
                            corners: 0,
                            z: 0.18,
                        });
                        let tw = shortcut_text_w.min((badge_w - 8.0).max(0.0));
                        let tx = bx + ((badge_w - tw) * 0.5).max(4.0);
                        let key_color = if is_selected {
                            theme.text_primary.with_alpha(0.88)
                        } else {
                            theme.text_muted.with_alpha(0.92)
                        };
                        clip.texts.push(UiText {
                            pos: [tx, text_y_centered(brect, typo.tiny_px)],
                            text: theme
                                .fit(shortcut_trim, (badge_w - 8.0).max(0.0), typo.tiny_px)
                                .into_owned(),
                            color: clean_color(key_color.0),
                            font_px: typo.tiny_px,
                            max_width: Some((badge_w - 8.0).max(0.0)),
                            z: 0.24,
                        });
                        right_x = bx - 6.0;
                    }
                }

                // Quiet category tag during flat search (`show_category_tags == true`): one
                // column, as wide on every row, its text starting at one edge.
                let cat_trim = category.trim();
                let row_right = row_rect[0] + row_rect[2] - 8.0;
                let tag_x = row_right - keycap_col_w - 6.0 - tag_col_w;
                if model.show_category_tags && tag_col_w > 0.0 && tag_x > left_x + 48.0 {
                    if !cat_trim.is_empty() {
                        let crect = [tag_x, badge_y, tag_col_w, badge_h];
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
                    right_x = tag_x - 6.0;
                }

                // Command label.
                let label_max_w = (right_x - left_x).max(0.0);
                if label_max_w > 6.0 && !label.is_empty() {
                    let color: Color = if is_selected {
                        theme.text_primary
                    } else if is_hovered {
                        theme.text_primary.with_alpha(0.92)
                    } else {
                        theme.text_primary.with_alpha(0.84)
                    };
                    clip.texts.push(UiText {
                        pos: [left_x, text_y_centered(row_rect, typo.font_px)],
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

    fn sample_grouped_palette() -> PaletteModel {
        let mut entries = vec![
            PaletteEntry::Header("Recent".into()),
            PaletteEntry::Item {
                index: 0,
                label: "Spawn Agent".into(),
                category: "Fleet & Terminals".into(),
                shortcut: "Super+A".into(),
            },
            PaletteEntry::Header("Fleet & Terminals".into()),
        ];
        for i in 1..25 {
            entries.push(PaletteEntry::Item {
                index: i,
                label: format!("Command Action {i:02}"),
                category: if i < 12 {
                    "Fleet & Terminals".into()
                } else {
                    "Windows & Layout".into()
                },
                shortcut: if i % 3 == 0 {
                    format!("Super+{i}")
                } else {
                    String::new()
                },
            });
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

    #[test]
    fn grouped_palette_top_anchors_and_emits_clip_region_and_scrollbar() {
        let theme = ThemeTokens::dark();
        let model = sample_grouped_palette();
        let vp_size = (1600.0, 1000.0);

        let metrics = palette_list_metrics(&model, vp_size, &theme);
        assert_eq!(metrics.card_rect[2], PALETTE_DEFAULT_WIDTH);
        assert_eq!(metrics.card_rect[3], PALETTE_DEFAULT_HEIGHT);
        // Horizontally centered and top-anchored around 14.5% of viewport height.
        assert!((metrics.card_rect[0] - 560.0).abs() <= 1.0);
        assert!((metrics.card_rect[1] - 145.0).abs() <= 2.0);
        assert!(metrics.max_scroll_px > 100.0);
        let (y0, y1) = metrics.item_y_span(0).expect("item 0 span");
        assert!(y1 > y0);
        assert!(metrics.item_y_span(999).is_none());

        let dl = build_palette(&model, vp_size, &theme);
        validate_draw_list(&dl).expect("grouped palette valid");

        // Backdrop & card shield order.
        assert_eq!(dl.hit_test(10.0, 10.0), Some("palette:backdrop"));
        assert_eq!(
            dl.hit_test(metrics.card_rect[0] + 2.0, metrics.card_rect[1] + 2.0),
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
        // Count badge and footer hint present.
        assert!(dl.texts.iter().any(|t| t.text == "25 / 25"));
        assert!(dl
            .texts
            .iter()
            .any(|t| t.text.contains("↑↓ move") && t.text.contains("Esc close")));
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
    fn filtered_search_shows_category_tags_and_rename_mode_is_compact() {
        let theme = ThemeTokens::warm();
        let search = PaletteModel {
            query: "split".into(),
            query_cursor: Some(3),
            entries: vec![PaletteEntry::Item {
                index: 0,
                label: "Split Right".into(),
                category: "Windows & Layout".into(),
                shortcut: "Super+D".into(),
            }],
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
        assert!(dl.clips[0].texts.iter().any(|t| t.text == "Super+D"));

        // Rename mode shrinks card height compactly.
        let rename = PaletteModel {
            query: "my-shell".into(),
            entries: vec![PaletteEntry::Item {
                index: 0,
                label: "Rename terminal to \"my-shell\"".into(),
                category: String::new(),
                shortcut: "Enter".into(),
            }],
            selected: 0,
            rename_mode: true,
            ..PaletteModel::default()
        };
        let rm = palette_list_metrics(&rename, (1600.0, 1000.0), &theme);
        assert!(
            rm.card_rect[3] < 200.0,
            "rename mode should stay compact: {}",
            rm.card_rect[3]
        );
        validate_draw_list(&build_palette(&rename, (1600.0, 1000.0), &theme))
            .expect("rename palette valid");
    }

    #[test]
    fn degenerate_and_custom_card_sizes_always_validate() {
        let theme = ThemeTokens::high_contrast();
        let mut model = sample_grouped_palette();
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
        assert!(empty.entries.is_empty());

        let full = sample_grouped_palette();
        let json = serde_json::to_string(&full).expect("serialize");
        let back: PaletteModel = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, full);
    }
}
